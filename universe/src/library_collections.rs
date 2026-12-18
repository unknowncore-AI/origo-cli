//! Virtual library organization. Collection title/description/parent are
//! versioned Universe content and relations; membership owns independent rows.
use crate::*;
use aros_storage::Sql;

pub(crate) const KIND: &str = "library_collection";
const PARENT: &str = "collection_parent";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectionSaveRequest {
    pub scope: Scope,
    pub command_id: String,
    #[serde(default)]
    pub base_ref: Option<ObjectRef>,
    pub title: String,
    pub description: String,
    #[serde(deserialize_with = "required_parent")]
    pub parent_ref: Option<ObjectRef>,
}

fn required_parent<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<ObjectRef>, D::Error> {
    Option::<ObjectRef>::deserialize(deserializer)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectionListRequest {
    pub scope: Scope,
    #[serde(default)]
    pub exact_scope: bool,
    #[serde(default)]
    pub parent_ref: Option<ObjectRef>,
    #[serde(default)]
    pub member_ref: Option<ObjectRef>,
    #[serde(default)]
    pub library_filter: Option<KnowledgeLibraryFilter>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default = "collection_limit")]
    pub limit: usize,
}

fn collection_limit() -> usize {
    50
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectionMemberUpdateRequest {
    pub scope: Scope,
    #[serde(default)]
    pub exact_scope: bool,
    pub command_id: String,
    pub collection_ref: ObjectRef,
    pub member_ref: ObjectRef,
    pub present: bool,
    #[serde(default)]
    pub expected_revision: Option<u64>,
}

pub(crate) fn install(connection: &Connection) -> Result<()> {
    const DDL: &str = "CREATE TABLE IF NOT EXISTS library_collection_nodes(
        origin TEXT NOT NULL,object_id TEXT NOT NULL,parent_origin TEXT,parent_object TEXT,
        PRIMARY KEY(origin,object_id),
        FOREIGN KEY(origin,object_id) REFERENCES objects(origin,object_id),
        CHECK((parent_origin IS NULL)=(parent_object IS NULL)));
        CREATE INDEX IF NOT EXISTS library_collection_parent ON library_collection_nodes(parent_origin,parent_object);
        CREATE TABLE IF NOT EXISTS library_memberships(
        collection_origin TEXT NOT NULL,collection_object TEXT NOT NULL,
        member_origin TEXT NOT NULL,member_object TEXT NOT NULL,
        revision BIGINT NOT NULL CHECK(revision>0),present BIGINT NOT NULL CHECK(present IN (0,1)),
        updated_at_ms BIGINT NOT NULL CHECK(updated_at_ms>=0),
        PRIMARY KEY(collection_origin,collection_object,member_origin,member_object),
        FOREIGN KEY(collection_origin,collection_object) REFERENCES objects(origin,object_id),
        FOREIGN KEY(member_origin,member_object) REFERENCES objects(origin,object_id));
        CREATE INDEX IF NOT EXISTS library_member_collections ON library_memberships(member_origin,member_object,present);";
    connection.execute_batch(Sql::new("Library collections", DDL, DDL))?;
    Ok(())
}

const UPSERT_NODE: Sql<'static> = Sql::new("Index library collection parent",
    "INSERT INTO library_collection_nodes(origin,object_id,parent_origin,parent_object) VALUES(?1,?2,?3,?4) ON CONFLICT(origin,object_id) DO UPDATE SET parent_origin=excluded.parent_origin,parent_object=excluded.parent_object",
    "INSERT INTO library_collection_nodes(origin,object_id,parent_origin,parent_object) VALUES($1,$2,$3,$4) ON CONFLICT(origin,object_id) DO UPDATE SET parent_origin=excluded.parent_origin,parent_object=excluded.parent_object");

/// Runs inside the publication writer transaction, so two opposing moves
/// cannot both pass the cycle check. Historical parent refs remain untouched.
pub(crate) fn index_publication(
    connection: &Connection,
    reference: &ObjectRef,
    kind: &str,
    scope: &Scope,
    relations: &[Relation],
) -> Result<()> {
    if kind != KIND {
        return Ok(());
    }
    let parents: Vec<_> = relations
        .iter()
        .filter(|relation| relation.predicate == PARENT)
        .collect();
    if parents.len() > 1 {
        return Err(Error::Invalid(
            "a library collection has at most one parent".into(),
        ));
    }
    let parent = parents.first().map(|relation| &relation.target);
    if let Some(parent) = parent {
        let owner = record(connection, parent, scope.read_scope(true))?;
        if owner["kind"] != KIND {
            return Err(Error::Invalid(
                "parent must be a library collection in the same scope".into(),
            ));
        }
        let cycle: bool = connection.query_row(Sql::new("Reject library collection cycles",
            "WITH RECURSIVE ancestors(origin,object_id) AS (SELECT ?1,?2 UNION SELECT n.parent_origin,n.parent_object FROM library_collection_nodes n JOIN ancestors a ON a.origin=n.origin AND a.object_id=n.object_id WHERE n.parent_origin IS NOT NULL) SELECT EXISTS(SELECT 1 FROM ancestors WHERE origin=?3 AND object_id=?4)",
            "WITH RECURSIVE ancestors(origin,object_id) AS (SELECT $1::text,$2::text UNION SELECT n.parent_origin,n.parent_object FROM library_collection_nodes n JOIN ancestors a ON a.origin=n.origin AND a.object_id=n.object_id WHERE n.parent_origin IS NOT NULL) SELECT EXISTS(SELECT 1 FROM ancestors WHERE origin=$3 AND object_id=$4)"),
            params![parent.origin,parent.object_id,reference.origin,reference.object_id],|row|row.get(0))?;
        if cycle {
            return Err(Error::Conflict(
                "collection parent would create a cycle".into(),
            ));
        }
    }
    connection.execute(
        UPSERT_NODE,
        params![
            reference.origin,
            reference.object_id,
            parent.map(|r| r.origin.as_str()),
            parent.map(|r| r.object_id.as_str())
        ],
    )?;
    Ok(())
}

/// Reconstruct only the tree projection. Membership is durable organization and
/// must never be cleared when content indexes or parent relations are rebuilt.
pub(crate) fn rebuild(connection: &Connection) -> Result<()> {
    install(connection)?;
    connection.execute(
        Sql::new(
            "Reset collection parent projection",
            "DELETE FROM library_collection_nodes",
            "DELETE FROM library_collection_nodes",
        ),
        [],
    )?;
    const REBUILD: &str = "INSERT INTO library_collection_nodes(origin,object_id,parent_origin,parent_object)
        SELECT o.origin,o.object_id,r.target_origin,r.target_object FROM objects o
        LEFT JOIN relations r ON r.origin=o.origin AND r.version_id=o.current_version AND r.predicate='collection_parent'
        WHERE o.kind='library_collection'";
    connection.execute(
        Sql::new("Rebuild collection parent projection", REBUILD, REBUILD),
        [],
    )?;
    const CYCLES: &str = "WITH RECURSIVE paths(start_origin,start_object,origin,object_id) AS (
        SELECT origin,object_id,parent_origin,parent_object FROM library_collection_nodes WHERE parent_origin IS NOT NULL
        UNION SELECT p.start_origin,p.start_object,n.parent_origin,n.parent_object FROM paths p
          JOIN library_collection_nodes n ON n.origin=p.origin AND n.object_id=p.object_id WHERE n.parent_origin IS NOT NULL)
        SELECT EXISTS(SELECT 1 FROM paths WHERE start_origin=origin AND start_object=object_id)";
    if connection.query_row(
        Sql::new("Validate rebuilt collection hierarchy", CYCLES, CYCLES),
        [],
        |row| row.get::<_, bool>(0),
    )? {
        return Err(Error::Integrity(
            "collection parent relations contain a cycle".into(),
        ));
    }
    const OWNERS: &str = "SELECT EXISTS(SELECT 1 FROM library_collection_nodes n
        JOIN objects child ON child.origin=n.origin AND child.object_id=n.object_id
        JOIN objects parent ON parent.origin=n.parent_origin AND parent.object_id=n.parent_object
        WHERE parent.kind!='library_collection' OR parent.scope!=child.scope)";
    if connection.query_row(
        Sql::new("Validate collection parent owners", OWNERS, OWNERS),
        [],
        |row| row.get::<_, bool>(0),
    )? {
        return Err(Error::Integrity(
            "collection parents must be collections in the same scope".into(),
        ));
    }
    Ok(())
}

fn collection(
    connection: &Connection,
    reference: &ObjectRef,
    scope: ReadScope<'_>,
) -> Result<Value> {
    let object = library::current(connection, reference, scope)?;
    if object["kind"] != KIND {
        return Err(Error::Invalid(
            "reference must identify a library collection".into(),
        ));
    }
    Ok(object)
}

fn reference(object: &Value) -> Result<ObjectRef> {
    Ok(serde_json::from_value(object["ref"].clone())?)
}

fn membership(
    connection: &Connection,
    collection: &ObjectRef,
    member: &ObjectRef,
) -> Result<Value> {
    let row = connection.query_row(Sql::new("Read library membership",
        "SELECT revision,present,updated_at_ms FROM library_memberships WHERE collection_origin=?1 AND collection_object=?2 AND member_origin=?3 AND member_object=?4",
        "SELECT revision,present,updated_at_ms FROM library_memberships WHERE collection_origin=$1 AND collection_object=$2 AND member_origin=$3 AND member_object=$4"),
        params![collection.origin,collection.object_id,member.origin,member.object_id],
        |row| Ok((row.get::<_,u64>(0)?,row.get::<_,i64>(1)?==1,row.get::<_,u64>(2)?)))?;
    let (revision, present, updated_at_ms) = row;
    Ok(
        json!({"collection_ref":collection,"member_ref":member,"revision":revision,"present":present,"updated_at_ms":updated_at_ms}),
    )
}

pub(crate) fn entry(
    connection: &Connection,
    object: Value,
    scope: ReadScope<'_>,
    member: Option<&ObjectRef>,
) -> Result<Value> {
    let current = reference(&object)?;
    let query = |pg| {
        let p = if pg { "$" } else { "?" };
        format!("SELECT parent.origin,parent.object_id,parent.current_version,
            (SELECT COUNT(*) FROM library_memberships m JOIN objects member ON member.origin=m.member_origin AND member.object_id=m.member_object
              LEFT JOIN object_library ml ON ml.origin=member.origin AND ml.object_id=member.object_id
              WHERE m.collection_origin=n.origin AND m.collection_object=n.object_id AND m.present=1
                AND {} AND COALESCE(ml.state,'active')!='trashed'),
            (SELECT COUNT(*) FROM library_collection_nodes child JOIN objects child_owner ON child_owner.origin=child.origin AND child_owner.object_id=child.object_id
              LEFT JOIN object_library cl ON cl.origin=child.origin AND cl.object_id=child.object_id
              WHERE child.parent_origin=n.origin AND child.parent_object=n.object_id AND {} AND COALESCE(cl.state,'active')!='trashed')
            FROM library_collection_nodes n LEFT JOIN objects parent ON parent.origin=n.parent_origin AND parent.object_id=n.parent_object AND {}
            WHERE n.origin={p}1 AND n.object_id={p}2",
            category::visible(pg,"member",3), category::visible(pg,"child_owner",3),category::visible(pg,"parent",3))
    };
    let row = connection.query(
        Sql::new("Project library collection", &query(false), &query(true)),
        params![current.origin, current.object_id, scope.key()?],
    )?;
    let row = row.first().ok_or(Error::NotFound)?;
    let parent = match row.get::<_, Option<String>>(0)? {
        Some(origin) => json!(ObjectRef {
            origin,
            object_id: row.get(1)?,
            version_id: row.get(2)?
        }),
        None => Value::Null,
    };
    let mut result = json!({"object":object,"parent_ref":parent,"member_count":row.get::<_,u64>(3)?,"child_count":row.get::<_,u64>(4)?});
    if let Some(member) = member {
        result["membership"] = membership(connection, &current, member)?;
    }
    Ok(result)
}

/// This predicate is composed into the existing library filter, whose outer
/// library_owner already resolves parsed candidates and scope visibility.
pub(crate) fn selection(pg: bool, argument: &str, scope: usize) -> String {
    let field = |name| category::json(argument, &["collection_ref", name], pg);
    let descendant = category::json(argument, &["include_descendants"], pg);
    let recursive = if pg {
        format!("COALESCE(({descendant})::boolean,false)")
    } else {
        format!("COALESCE({descendant},0)=1")
    };
    format!("({} IS NULL OR EXISTS(SELECT 1 FROM library_memberships member
        WHERE member.present=1 AND member.member_origin=library_owner.origin AND member.member_object=library_owner.object_id
        AND (member.collection_origin,member.collection_object) IN (WITH RECURSIVE selected_collections(origin,object_id) AS (
        SELECT root.origin,root.object_id FROM objects root JOIN versions root_version ON root_version.origin=root.origin AND root_version.object_id=root.object_id
          WHERE root.origin={} AND root.object_id={} AND root_version.version_id={} AND root.kind='library_collection' AND {}
        UNION SELECT child.origin,child.object_id FROM library_collection_nodes child
          JOIN selected_collections parent ON child.parent_origin=parent.origin AND child.parent_object=parent.object_id
          JOIN objects child_owner ON child_owner.origin=child.origin AND child_owner.object_id=child.object_id
          LEFT JOIN object_library child_library ON child_library.origin=child.origin AND child_library.object_id=child.object_id
          WHERE {recursive} AND COALESCE(child_library.state,'active')!='trashed' AND {})
        SELECT origin,object_id FROM selected_collections)))",
        field("origin"),field("origin"),field("object_id"),field("version_id"),
        category::visible(pg,"root",scope),category::visible(pg,"child_owner",scope))
}

impl Store {
    pub fn library_collection_read<'a>(
        &self,
        reference: &ObjectRef,
        scope: impl Into<ReadScope<'a>>,
    ) -> Result<Value> {
        self.check_storage()?;
        let scope = scope.into();
        let object = collection(&self.connection, reference, scope)?;
        entry(&self.connection, object, scope, None)
    }

    pub fn library_collection_save(&mut self, request: CollectionSaveRequest) -> Result<Value> {
        self.check_storage()?;
        let encoded = hash(&serde_json::to_vec(
            &json!({"op":"library_collection_save","request":request}),
        )?);
        if let Some(result) = replay(&self.connection, &request.command_id, &encoded)? {
            return Ok(result);
        }
        let mut previous = None;
        let mut relations = Vec::new();
        if let Some(reference) = &request.base_ref {
            if reference.origin != self.origin {
                return Err(Error::Invalid(
                    "editing a collection requires its publication origin".into(),
                ));
            }
            let object = record(&self.connection, reference, request.scope.read_scope(true))?;
            if object["kind"] != KIND {
                return Err(Error::Invalid(
                    "reference must identify a library collection".into(),
                ));
            }
            for row in self.connection.query(
                Q::RelationRows.sql(),
                params![reference.origin, reference.version_id],
            )? {
                let predicate: String = row.get(0)?;
                if predicate != PARENT {
                    relations.push(Relation {
                        predicate,
                        target: ObjectRef {
                            origin: row.get(1)?,
                            object_id: row.get(2)?,
                            version_id: row.get(3)?,
                        },
                        conditions: serde_json::from_str(&row.get::<_, String>(4)?)?,
                        sources: serde_json::from_str(&row.get::<_, String>(5)?)?,
                    });
                }
            }
            previous = Some(object);
        }
        if let Some(parent) = &request.parent_ref {
            relations.push(Relation {
                predicate: PARENT.into(),
                target: parent.clone(),
                conditions: BTreeMap::new(),
                sources: Vec::new(),
            });
        }
        let scope = request.scope.clone();
        let mut metadata: BTreeMap<String, Value> = previous
            .as_ref()
            .map(|v| serde_json::from_value(v["metadata"].clone()))
            .transpose()?
            .unwrap_or_default();
        metadata.insert("description".into(), json!(request.description));
        let publish = PublishRequest {
            command_id: request.command_id,
            scope: request.scope,
            kind: KIND.into(),
            title: request.title,
            text: Some(String::new()),
            source_path: None,
            media_type: Some("text/plain; charset=utf-8".into()),
            object_id: request.base_ref.as_ref().map(|r| r.object_id.clone()),
            expected_version: request.base_ref.as_ref().map(|r| r.version_id.clone()),
            metadata,
            sources: previous
                .as_ref()
                .map(|v| serde_json::from_value(v["sources"].clone()))
                .transpose()?
                .unwrap_or_default(),
            relations,
        };
        self.publish_with_projection(publish, &encoded, |connection, object| {
            entry(connection, object, scope.read_scope(false), None)
        })
    }

    pub fn library_collection_list(&self, request: CollectionListRequest) -> Result<Value> {
        self.check_storage()?;
        check_limit(request.limit)?;
        if request.parent_ref.is_some() && request.member_ref.is_some() {
            return Err(Error::Invalid(
                "select a parent or a member, not both".into(),
            ));
        }
        let scope = request.scope.read_scope(request.exact_scope);
        let filter = library::filter_json(request.library_filter.as_ref())?;
        if let Some(parent) = &request.parent_ref {
            collection(&self.connection, parent, scope)?;
        }
        let member = request
            .member_ref
            .as_ref()
            .map(|r| {
                library::current(&self.connection, r, scope).and_then(|object| reference(&object))
            })
            .transpose()?;
        let fingerprint = hash(&serde_json::to_vec(&json!([
            "library_collection_list",
            scope,
            request.parent_ref,
            member.as_ref().map(|r| (&r.origin, &r.object_id)),
            filter
        ]))?);
        let page = self.cursor(request.cursor.as_deref(), fingerprint)?;
        let query = |pg| {
            let p = if pg { "$" } else { "?" };
            let cast = if pg { "::text" } else { "" };
            format!("SELECT v.seq,v.origin,v.object_id,v.version_id FROM versions v
                JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id
                JOIN library_collection_nodes n ON n.origin=o.origin AND n.object_id=o.object_id
                WHERE {} AND {} AND v.seq>{p}2 AND v.seq<={p}3
                  AND v.revision=(SELECT MAX(w.revision) FROM versions w WHERE w.origin=o.origin AND w.object_id=o.object_id AND w.seq<={p}3)
                  AND (({p}8{cast} IS NULL AND (({p}6{cast} IS NULL AND n.parent_origin IS NULL) OR (n.parent_origin={p}6 AND n.parent_object={p}7)))
                    OR ({p}8{cast} IS NOT NULL AND EXISTS(SELECT 1 FROM library_memberships m WHERE m.collection_origin=n.origin AND m.collection_object=n.object_id AND m.member_origin={p}8 AND m.member_object={p}9 AND m.present=1)))
                ORDER BY v.seq LIMIT {p}4",category::visible(pg,"o",1),library::selection(pg,"o","v",1,5))
        };
        let rows = self.connection.query(
            Sql::new("List library collections", &query(false), &query(true)),
            params![
                scope.key()?,
                page.after,
                page.through,
                request.limit as i64 + 1,
                filter,
                request.parent_ref.as_ref().map(|r| r.origin.as_str()),
                request.parent_ref.as_ref().map(|r| r.object_id.as_str()),
                member.as_ref().map(|r| r.origin.as_str()),
                member.as_ref().map(|r| r.object_id.as_str())
            ],
        )?;
        let mut result = self.object_page(
            rows.iter()
                .map(row_identity)
                .collect::<aros_storage::Result<Vec<_>>>()?,
            scope,
            page,
            request.limit,
        )?;
        let objects = std::mem::take(result["items"].as_array_mut().unwrap());
        result["items"] = json!(objects
            .into_iter()
            .map(|object| entry(&self.connection, object, scope, member.as_ref()))
            .collect::<Result<Vec<_>>>()?);
        result.as_object_mut().unwrap().remove("source_cut");
        Ok(result)
    }

    pub fn library_member_update(
        &mut self,
        request: CollectionMemberUpdateRequest,
    ) -> Result<Value> {
        self.check_storage()?;
        request.scope.key()?;
        if request.command_id.trim().is_empty() {
            return Err(Error::Invalid(
                "collection member command_id must not be empty".into(),
            ));
        }
        let encoded = hash(&serde_json::to_vec(
            &json!({"op":"library_member_update","request":request}),
        )?);
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.query_row(Q::WriterLock.sql(), [], |_| Ok(()))?;
        catalog::check_marker(&self.root, &self.storage, Some(&self.origin))?;
        let scope = request.scope.read_scope(false);
        let selected = collection(&transaction, &request.collection_ref, scope)?;
        if serde_json::from_value::<Scope>(selected["scope"].clone())? != request.scope {
            return Err(Error::NotFound);
        }
        let collection = reference(&selected)?;
        let object = library::current(
            &transaction, &request.member_ref, request.scope.read_scope(request.exact_scope),
        )?;
        if object["kind"] == KIND {
            return Err(Error::Invalid(
                "use a collection parent to organize collections".into(),
            ));
        }
        let member = reference(&object)?;
        if let Some(result) = replay(&transaction, &request.command_id, &encoded)? {
            return Ok(result);
        }
        let revision = transaction.query_row(Sql::new("Membership revision",
            "SELECT revision FROM library_memberships WHERE collection_origin=?1 AND collection_object=?2 AND member_origin=?3 AND member_object=?4",
            "SELECT revision FROM library_memberships WHERE collection_origin=$1 AND collection_object=$2 AND member_origin=$3 AND member_object=$4"),
            params![collection.origin,collection.object_id,member.origin,member.object_id],|row|row.get::<_,u64>(0)).optional()?.unwrap_or(0);
        if request
            .expected_revision
            .is_some_and(|expected| expected != revision)
        {
            return Err(Error::Conflict(
                "collection membership revision has changed".into(),
            ));
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        transaction.execute(Sql::new("Update library membership",
            "INSERT INTO library_memberships(collection_origin,collection_object,member_origin,member_object,revision,present,updated_at_ms) VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(collection_origin,collection_object,member_origin,member_object) DO UPDATE SET revision=excluded.revision,present=excluded.present,updated_at_ms=excluded.updated_at_ms",
            "INSERT INTO library_memberships(collection_origin,collection_object,member_origin,member_object,revision,present,updated_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(collection_origin,collection_object,member_origin,member_object) DO UPDATE SET revision=excluded.revision,present=excluded.present,updated_at_ms=excluded.updated_at_ms"),
            params![collection.origin,collection.object_id,member.origin,member.object_id,revision+1,i64::from(request.present),now])?;
        let response = membership(&transaction, &collection, &member)?;
        transaction.execute(
            Q::InsertCommand.sql(),
            params![
                request.command_id,
                encoded,
                serde_json::to_string(&response)?
            ],
        )?;
        transaction.commit()?;
        Ok(response)
    }
}
