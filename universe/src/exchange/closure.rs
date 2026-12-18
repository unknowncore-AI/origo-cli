//! Complete v1 collection closure, including one retained enclosing archive path.
//! Catalog membership is only a candidate lookup; immutable manifests validate it.
use super::*;
use aros_storage::Sql;

impl Store {
    pub(super) fn closure_version(
        &self,
        versions: &Spool,
        reference: &ObjectRef,
        scope: &Scope,
        cut: Option<i64>,
    ) -> Result<BundleVersion> {
        if let Some(version) = versions.get(reference)? {
            return Ok(version);
        }
        let Some(cut) = cut else {
            return Err(Error::Integrity(
                "bundle is missing a selected collection dependency".into(),
            ));
        };
        let present: bool = self.connection.query_row(Sql::new("Pinned exchange version",
            "SELECT EXISTS(SELECT 1 FROM versions WHERE origin=?1 AND object_id=?2 AND version_id=?3 AND seq<=?4)",
            "SELECT EXISTS(SELECT 1 FROM versions WHERE origin=$1 AND object_id=$2 AND version_id=$3 AND seq<=$4)"),
            params![reference.origin,reference.object_id,reference.version_id,cut], |row| row.get(0))?;
        if !present {
            return Err(Error::NotFound);
        }
        bundle_version(&self.connection, reference, scope)
    }

    fn closure_add(
        &self,
        versions: &mut Spool,
        version: &BundleVersion,
        scope: &Scope,
    ) -> Result<()> {
        if versions.get(&version.reference)?.is_none() {
            versions.push(version, scope)?;
        }
        versions.mark(&version.reference)
    }

    fn closure_current(
        &self,
        versions: &Spool,
        version: &BundleVersion,
        cut: Option<i64>,
    ) -> Result<bool> {
        let Some(cut) = cut else {
            return versions.is_current(version);
        };
        Ok(self.connection.query_row(Sql::new("Exchange source head at cut",
            "SELECT COALESCE(MAX(revision),0)=?4 FROM versions WHERE origin=?1 AND object_id=?2 AND seq<=?3",
            "SELECT COALESCE(MAX(revision),0)=$4 FROM versions WHERE origin=$1 AND object_id=$2 AND seq<=$3"),
            params![version.reference.origin,version.reference.object_id,cut,version.revision], |row| row.get(0))?)
    }

    fn closure_parents(
        &self,
        versions: &Spool,
        reference: &ObjectRef,
        scope: &Scope,
        cut: Option<i64>,
        after: i64,
        historical: bool,
    ) -> Result<Vec<(i64, ObjectRef)>> {
        let Some(cut) = cut else {
            return versions.parents(reference, after, historical);
        };
        let sql = |pg| {
            let p = if pg { "$" } else { "?" };
            let history = if pg { "$7::boolean" } else { "?7=1" };
            format!(
                "SELECT DISTINCT cv.seq,cv.origin,cv.object_id,cv.version_id
                FROM collection_members cm JOIN versions cv ON cv.seq=cm.parent_seq
                JOIN objects co ON co.origin=cv.origin AND co.object_id=cv.object_id
                WHERE {} AND cv.seq<={p}2 AND cv.seq>{p}6
                  AND cm.target_origin={p}3 AND cm.target_object={p}4 AND cm.target_version={p}5
                  AND ({history} OR cv.revision=(SELECT MAX(n.revision) FROM versions n
                    WHERE n.origin=cv.origin AND n.object_id=cv.object_id AND n.seq<={p}2))
                ORDER BY cv.seq LIMIT 128",
                category::visible(pg, "co", 1)
            )
        };
        let rows = self.connection.query(
            Sql::new(
                "Enclosing collections at exchange cut",
                &sql(false),
                &sql(true),
            ),
            params![
                scope.read_scope(false).key()?,
                cut,
                reference.origin,
                reference.object_id,
                reference.version_id,
                after,
                historical
            ],
        )?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    row.get(0)?,
                    ObjectRef {
                        origin: row.get(1)?,
                        object_id: row.get(2)?,
                        version_id: row.get(3)?,
                    },
                ))
            })
            .collect()
    }

    fn check_enclosing(&self, parent: &BundleVersion, child: &BundleVersion) -> Result<()> {
        let mut found = false;
        if !is_collection(parent)? {
            return Err(Error::Integrity(
                "archive parent is not a collection".into(),
            ));
        }
        self.visit_collection(
            parent,
            None,
            &mut |entry| {
                if let CollectionEntry::File(CollectionFile(Some(member))) =
                    serde_json::from_value(entry.clone())?
                {
                    if member.reference == child.reference {
                        check_dependency(&member.reference, Some(&member), child)?;
                        found = true;
                    }
                }
                Ok(())
            },
            None,
        )?;
        if !found {
            return Err(Error::Integrity(
                "archive parent does not retain the pinned member".into(),
            ));
        }
        Ok(())
    }

    fn enclosing_path(
        &self,
        versions: &Spool,
        source: &ObjectRef,
        scope: &Scope,
        cut: Option<i64>,
    ) -> Result<Vec<ObjectRef>> {
        if versions.rooted(source)? {
            return Ok(Vec::new());
        }
        // A selected historical reference can use its historical enclosing path.
        // Prefer a currently retained path, without exporting every other parent.
        for historical in [false, true] {
            versions.reset_walk()?;
            versions.walk_push(source, None)?;
            let mut after = 0;
            while let Some((id, reference)) = versions.walk_next(after)? {
                after = id;
                let version = self.closure_version(versions, &reference, scope, cut)?;
                if version.kind == "collection_member" {
                    let mut parent_after = -1;
                    loop {
                        let parents = self.closure_parents(
                            versions,
                            &reference,
                            scope,
                            cut,
                            parent_after,
                            historical,
                        )?;
                        if parents.is_empty() {
                            break;
                        }
                        for (at, parent_ref) in parents {
                            parent_after = at;
                            if versions.walk_seen(&parent_ref)? {
                                continue;
                            }
                            let parent = self.closure_version(versions, &parent_ref, scope, cut)?;
                            self.check_enclosing(&parent, &version)?;
                            versions.walk_push(&parent_ref, Some(id))?;
                        }
                    }
                } else if version.kind == "material" {
                    if !historical && !self.closure_current(versions, &version, cut)? {
                        continue;
                    }
                    if let Some(next) = archive_source(&version)? {
                        let dependency = self.closure_version(versions, &next, scope, cut)?;
                        check_dependency(&next, None, &dependency)?;
                        versions.walk_push(&next, Some(id))?;
                    } else {
                        return versions.walk_path(id);
                    }
                } else {
                    return Err(Error::Integrity(
                        "archive lineage does not name a retained material or member".into(),
                    ));
                }
            }
        }
        Err(Error::Integrity(
            "nested archive has no retained enclosing source in the selected scope".into(),
        ))
    }

    pub(super) fn expand_collection_closure(
        &self,
        versions: &mut Spool,
        scope: &Scope,
        cut: Option<i64>,
    ) -> Result<()> {
        while let Some(version) = versions.next_selected()? {
            self.collection_dependencies(&version, |reference, member| {
                let dependency = self.closure_version(versions, reference, scope, cut)?;
                check_dependency(reference, member, &dependency)?;
                self.closure_add(versions, &dependency, scope)?;
                if member.is_none() && dependency.kind == "collection_member" {
                    for reference in self.enclosing_path(versions, reference, scope, cut)? {
                        let ancestor = self.closure_version(versions, &reference, scope, cut)?;
                        self.closure_add(versions, &ancestor, scope)?;
                        versions.mark_rooted(&reference)?;
                    }
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    pub(super) fn index_bundle_parents(&self, versions: &Spool) -> Result<()> {
        // Build only disposable lookup rows from the verified bundle's own
        // manifests. No destination catalog or unrelated relations supply roots.
        for ordinal in 0..versions.len() {
            self.collection_dependencies(&versions.at(ordinal)?, |reference, member| {
                let dependency = versions.get(reference)?.ok_or_else(|| {
                    Error::Integrity("bundle is missing a selected collection dependency".into())
                })?;
                check_dependency(reference, member, &dependency)?;
                if member.is_some() {
                    versions.add_parent(ordinal, reference)?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }
}
