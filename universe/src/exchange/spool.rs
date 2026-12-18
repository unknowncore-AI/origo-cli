//! Disposable exchange working set. The catalog and immutable bytes retain
//! authority; this file only bounds memory while validating a complete bundle.
use super::*;
use rusqlite::OptionalExtension as _;

pub(crate) struct Spool {
    db: rusqlite::Connection,
    _file: NamedTempFile,
    count: usize,
    pub exported_by: String,
}

impl Spool {
    pub fn new(content: &ContentStore, exported_by: String) -> Result<Self> {
        let file = content.staging_file()?;
        let db = rusqlite::Connection::open(file.path())?;
        db.execute_batch("PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
            PRAGMA cache_size=-2048; PRAGMA temp_store=FILE;
            CREATE TABLE versions(ordinal INTEGER PRIMARY KEY,origin TEXT NOT NULL,
                object TEXT NOT NULL,version TEXT NOT NULL,revision INTEGER NOT NULL,
                body TEXT NOT NULL,selected INTEGER NOT NULL DEFAULT 0,rooted INTEGER NOT NULL DEFAULT 0,
                copied_ref TEXT,UNIQUE(origin,version));
            CREATE INDEX object_revisions ON versions(origin,object,revision);
            CREATE INDEX selected_queue ON versions(selected,ordinal);
            CREATE TABLE blobs(sha256 TEXT PRIMARY KEY,size INTEGER NOT NULL,present INTEGER NOT NULL DEFAULT 0);
            CREATE TABLE parents(parent INTEGER NOT NULL,origin TEXT NOT NULL,version TEXT NOT NULL,
                PRIMARY KEY(origin,version,parent));
            CREATE TABLE walk(id INTEGER PRIMARY KEY,reference TEXT NOT NULL,origin TEXT NOT NULL,
                version TEXT NOT NULL,previous INTEGER,UNIQUE(origin,version));
            BEGIN;")?;
        Ok(Self {
            db,
            _file: file,
            count: 0,
            exported_by,
        })
    }
    pub fn len(&self) -> usize {
        self.count
    }
    pub fn push(&mut self, version: &BundleVersion, scope: &Scope) -> Result<()> {
        validate_version(version, scope)?;
        if self.get(&version.reference)?.is_some() {
            return Err(Error::Invalid(
                "invalid or repeated immutable version".into(),
            ));
        }
        self.db.execute(
            "INSERT INTO versions(ordinal,origin,object,version,revision,body) VALUES(?1,?2,?3,?4,?5,?6)",
            rusqlite::params![
                self.count,
                version.reference.origin,
                version.reference.object_id,
                version.reference.version_id,
                version.revision,
                serde_json::to_string(version)?
            ],
        )?;
        self.add_blob(&version.sha256, version.size_bytes)?;
        self.count += 1;
        Ok(())
    }
    fn add_blob(&self, digest: &str, size: u64) -> Result<()> {
        self.db.execute(
            "INSERT OR IGNORE INTO blobs(sha256,size) VALUES(?1,?2)",
            rusqlite::params![digest, size],
        )?;
        let saved: u64 =
            self.db
                .query_row("SELECT size FROM blobs WHERE sha256=?1", [digest], |row| {
                    row.get(0)
                })?;
        if saved != size {
            return Err(Error::Integrity(
                "one content hash has conflicting sizes".into(),
            ));
        }
        Ok(())
    }
    pub fn at(&self, ordinal: usize) -> Result<BundleVersion> {
        let text: String = self.db.query_row(
            "SELECT body FROM versions WHERE ordinal=?1",
            [ordinal],
            |row| row.get(0),
        )?;
        Ok(serde_json::from_str(&text)?)
    }
    pub fn get(&self, reference: &ObjectRef) -> Result<Option<BundleVersion>> {
        let text: Option<String> = self
            .db
            .query_row(
                "SELECT body FROM versions WHERE origin=?1 AND version=?2",
                rusqlite::params![reference.origin, reference.version_id],
                |row| row.get(0),
            )
            .optional()?;
        text.map(|text| {
            let version: BundleVersion = serde_json::from_str(&text)?;
            if version.reference != *reference {
                return Err(Error::Integrity(
                    "version identity belongs to another object".into(),
                ));
            }
            Ok(version)
        })
        .transpose()
    }
    pub fn mark(&self, reference: &ObjectRef) -> Result<()> {
        self.db.execute(
            "UPDATE versions SET selected=1 WHERE origin=?1 AND version=?2 AND selected=0",
            rusqlite::params![reference.origin, reference.version_id],
        )?;
        Ok(())
    }
    pub fn next_selected(&self) -> Result<Option<BundleVersion>> {
        let ordinal: Option<usize> = self
            .db
            .query_row(
                "SELECT ordinal FROM versions WHERE selected=1 ORDER BY ordinal LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        ordinal
            .map(|ordinal| {
                self.db
                    .execute("UPDATE versions SET selected=2 WHERE ordinal=?1", [ordinal])?;
                self.at(ordinal)
            })
            .transpose()
    }
    pub fn mark_rooted(&self, reference: &ObjectRef) -> Result<()> {
        self.db.execute(
            "UPDATE versions SET rooted=1 WHERE origin=?1 AND version=?2",
            rusqlite::params![reference.origin, reference.version_id],
        )?;
        Ok(())
    }
    pub fn rooted(&self, reference: &ObjectRef) -> Result<bool> {
        Ok(self
            .db
            .query_row(
                "SELECT rooted FROM versions WHERE origin=?1 AND version=?2",
                rusqlite::params![reference.origin, reference.version_id],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(false))
    }
    pub fn is_current(&self, version: &BundleVersion) -> Result<bool> {
        Ok(self.db.query_row("SELECT NOT EXISTS(SELECT 1 FROM versions WHERE origin=?1 AND object=?2 AND revision>?3)",
            rusqlite::params![version.reference.origin,version.reference.object_id,version.revision], |row| row.get(0))?)
    }
    pub fn add_parent(&self, parent: usize, reference: &ObjectRef) -> Result<()> {
        self.db.execute(
            "INSERT OR IGNORE INTO parents(parent,origin,version) VALUES(?1,?2,?3)",
            rusqlite::params![parent, reference.origin, reference.version_id],
        )?;
        Ok(())
    }
    pub fn parents(
        &self,
        reference: &ObjectRef,
        after: i64,
        historical: bool,
    ) -> Result<Vec<(i64, ObjectRef)>> {
        let mut statement = self.db.prepare("SELECT p.parent,v.body FROM parents p JOIN versions v ON v.ordinal=p.parent
            WHERE p.origin=?1 AND p.version=?2 AND p.parent>?3
              AND (?4 OR NOT EXISTS(SELECT 1 FROM versions n WHERE n.origin=v.origin AND n.object=v.object AND n.revision>v.revision))
            ORDER BY p.parent LIMIT 128")?;
        let mut rows = statement.query(rusqlite::params![
            reference.origin,
            reference.version_id,
            after,
            historical
        ])?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            let version: BundleVersion = serde_json::from_str(&row.get::<_, String>(1)?)?;
            result.push((row.get(0)?, version.reference));
        }
        Ok(result)
    }
    pub fn reset_walk(&self) -> Result<()> {
        self.db.execute("DELETE FROM walk", [])?;
        Ok(())
    }
    pub fn walk_push(&self, reference: &ObjectRef, previous: Option<i64>) -> Result<()> {
        self.db.execute(
            "INSERT OR IGNORE INTO walk(reference,origin,version,previous) VALUES(?1,?2,?3,?4)",
            rusqlite::params![
                serde_json::to_string(reference)?,
                reference.origin,
                reference.version_id,
                previous
            ],
        )?;
        Ok(())
    }
    pub fn walk_seen(&self, reference: &ObjectRef) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM walk WHERE origin=?1 AND version=?2)",
            rusqlite::params![reference.origin, reference.version_id],
            |row| row.get(0),
        )?)
    }
    pub fn walk_next(&self, after: i64) -> Result<Option<(i64, ObjectRef)>> {
        let row: Option<(i64, String)> = self
            .db
            .query_row(
                "SELECT id,reference FROM walk WHERE id>?1 ORDER BY id LIMIT 1",
                [after],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        row.map(|(id, reference)| Ok((id, serde_json::from_str(&reference)?)))
            .transpose()
    }
    pub fn walk_path(&self, mut id: i64) -> Result<Vec<ObjectRef>> {
        let mut path = Vec::new();
        loop {
            let (reference, previous): (String, Option<i64>) = self.db.query_row(
                "SELECT reference,previous FROM walk WHERE id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            path.push(serde_json::from_str(&reference)?);
            match previous {
                Some(previous) => id = previous,
                None => break,
            }
        }
        path.reverse();
        Ok(path)
    }
    pub fn all_selected(&self) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM versions WHERE selected=0)",
            [],
            |row| row.get(0),
        )?)
    }
    pub fn set_copy(&self, reference: &ObjectRef, copied: &ObjectRef) -> Result<()> {
        self.db.execute(
            "UPDATE versions SET copied_ref=?3 WHERE origin=?1 AND version=?2",
            rusqlite::params![
                reference.origin,
                reference.version_id,
                serde_json::to_string(copied)?
            ],
        )?;
        Ok(())
    }
    pub fn copied(&self, reference: &ObjectRef) -> Result<ObjectRef> {
        self.copy_mapping(reference)?
            .ok_or_else(|| Error::Integrity("copy is missing a pinned collection member".into()))
    }
    pub fn copy_mapping(&self, reference: &ObjectRef) -> Result<Option<ObjectRef>> {
        let text: Option<String> = self
            .db
            .query_row(
                "SELECT copied_ref FROM versions WHERE origin=?1 AND version=?2 AND object=?3",
                rusqlite::params![reference.origin, reference.version_id, reference.object_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        text.map(|text| serde_json::from_str(&text).map_err(Error::from))
            .transpose()
    }
    pub fn blob_count(&self) -> Result<usize> {
        Ok(self
            .db
            .query_row("SELECT COUNT(*) FROM blobs", [], |row| row.get(0))?)
    }
    pub fn blobs(&self, mut visit: impl FnMut(&str, u64) -> Result<()>) -> Result<()> {
        let mut query = self
            .db
            .prepare("SELECT sha256,size FROM blobs ORDER BY sha256")?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            visit(&row.get::<_, String>(0)?, row.get(1)?)?;
        }
        Ok(())
    }
    pub fn accept_blob(&self, digest: &str, size: u64) -> Result<()> {
        let existing: Option<(u64, bool)> = self
            .db
            .query_row(
                "SELECT size,present FROM blobs WHERE sha256=?1",
                [digest],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        match existing {
            Some((expected, false)) if expected == size => {}
            Some((_, false)) => {
                return Err(Error::Integrity(
                    "blob type or size does not match manifest".into(),
                ))
            }
            _ => return Err(Error::Invalid("duplicate or unselected blob".into())),
        }
        self.db
            .execute("UPDATE blobs SET present=1 WHERE sha256=?1", [digest])?;
        Ok(())
    }
    pub fn complete_blobs(&self) -> Result<()> {
        let missing: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM blobs WHERE present=0)",
            [],
            |row| row.get(0),
        )?;
        if missing {
            return Err(Error::Integrity("archive is missing selected blobs".into()));
        }
        Ok(())
    }
    pub fn manifest(&self, output: &mut impl Write) -> Result<()> {
        output.write_all(
            b"{\"format\":\"aros-universe-bundle\",\"format_version\":1,\"exported_by\":",
        )?;
        serde_json::to_writer(&mut *output, &self.exported_by)?;
        output.write_all(b",\"versions\":[")?;
        for ordinal in 0..self.len() {
            if ordinal != 0 {
                output.write_all(b",")?;
            }
            serde_json::to_writer(&mut *output, &self.at(ordinal)?)?;
        }
        output.write_all(b"]}")?;
        Ok(())
    }
}

fn validate_version(version: &BundleVersion, scope: &Scope) -> Result<()> {
    version.scope.key()?;
    validate_ref(&version.reference)?;
    if version.revision < 1
        || version.size_bytes > i64::MAX as u64
        || !valid_digest(&version.sha256)
        || version.kind.trim().is_empty()
        || version.title.trim().is_empty()
    {
        return Err(Error::Invalid("invalid immutable version".into()));
    }
    if version.scope.user_id != scope.user_id
        || version.scope.workspace_id != scope.workspace_id
        || (scope.project_id.is_some()
            && version.scope.project_id.is_some()
            && scope.project_id != version.scope.project_id)
    {
        return Err(Error::NotFound);
    }
    for relation in &version.relations {
        validate_ref(&relation.target)?;
        if relation.predicate.trim().is_empty() {
            return Err(Error::Invalid(
                "relation predicate must not be empty".into(),
            ));
        }
    }
    Ok(())
}
