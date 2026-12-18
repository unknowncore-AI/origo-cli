//! Rebuildable membership/search projection of immutable collection manifests.
//! The manifest owns paths; member objects retain their content identity.
use crate::{category, content::ContentStore, material_identity, search, Error, ObjectRef, ReadScope, Result, Scope, TEXT_INDEX_LIMIT_BYTES};
use aros_storage::{params, Connection, Sql};
use serde::{de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor}, Deserialize};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fmt, io::BufReader};

pub(crate) fn install(connection: &Connection) -> Result<()> {
    const DDL: &str = "CREATE TABLE IF NOT EXISTS collection_members(
        parent_seq BIGINT NOT NULL REFERENCES versions(seq),ordinal BIGINT NOT NULL,
        path TEXT NOT NULL,target_origin TEXT NOT NULL,target_object TEXT NOT NULL,target_version TEXT NOT NULL,
        PRIMARY KEY(parent_seq,ordinal));
        CREATE INDEX IF NOT EXISTS collection_member_targets ON collection_members(target_origin,target_object,target_version,parent_seq);";
    connection.execute_batch(Sql::new("Collection membership index", DDL, DDL))?;
    Ok(())
}

fn declared(kind: &str, metadata: &BTreeMap<String, Value>) -> bool {
    kind == "material" && metadata.get("collection").is_some_and(|value| value["schema_version"] == 1)
}

#[derive(Deserialize)]
struct Entry {
    kind: String,
    path: String,
    #[serde(rename = "ref", default, deserialize_with = "present_reference")]
    reference: Option<ObjectRef>,
}
fn present_reference<'de, D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Option<ObjectRef>, D::Error> {
    ObjectRef::deserialize(deserializer).map(Some)
}
struct Entries<'a>(&'a mut dyn FnMut(u64, Entry) -> Result<()>);
impl<'de> Visitor<'de> for Entries<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("collection entries") }
    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> std::result::Result<(), S::Error> {
        let mut ordinal = 0;
        while let Some(entry) = seq.next_element()? {
            (self.0)(ordinal, entry).map_err(serde::de::Error::custom)?;
            ordinal += 1;
        }
        Ok(())
    }
}
impl<'de> DeserializeSeed<'de> for Entries<'_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> std::result::Result<(), D::Error> {
        deserializer.deserialize_seq(self)
    }
}
struct Manifest<'a>(&'a mut dyn FnMut(u64, Entry) -> Result<()>);
impl<'de> Visitor<'de> for Manifest<'_> {
    type Value = Scope;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("material collection manifest") }
    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> std::result::Result<Scope, M::Error> {
        let (mut version, mut kind, mut scope, mut entries) = (None, None, None, false);
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "schema_version" => version = Some(map.next_value::<u64>()?),
                "kind" => kind = Some(map.next_value::<String>()?),
                "scope" => scope = Some(map.next_value::<Scope>()?),
                "entries" if !entries => { map.next_value_seed(Entries(&mut *self.0))?; entries = true; }
                "entries" => return Err(serde::de::Error::custom("duplicate collection entries")),
                _ => { map.next_value::<IgnoredAny>()?; }
            }
        }
        if version != Some(1) || kind.as_deref() != Some("material_collection") || !entries {
            return Err(serde::de::Error::custom("unsupported collection manifest"));
        }
        scope.ok_or_else(|| serde::de::Error::custom("collection scope is missing"))
    }
}
impl<'de> DeserializeSeed<'de> for Manifest<'_> {
    type Value = Scope;
    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> std::result::Result<Scope, D::Error> {
        deserializer.deserialize_map(self)
    }
}

fn flush(connection: &Connection, parent: i64, rows: &mut Vec<Value>) -> Result<()> {
    if rows.is_empty() { return Ok(()); }
    connection.execute(Sql::new("Index collection members",
        "INSERT INTO collection_members SELECT ?1,json_extract(value,'$.ordinal'),json_extract(value,'$.path'),json_extract(value,'$.origin'),json_extract(value,'$.object'),json_extract(value,'$.version') FROM json_each(?2)",
        "INSERT INTO collection_members SELECT $1,(value->>'ordinal')::bigint,value->>'path',value->>'origin',value->>'object',value->>'version' FROM jsonb_array_elements(($2::text)::jsonb)"),
        params![parent, serde_json::to_string(rows)?])?;
    rows.clear();
    Ok(())
}

pub(crate) fn index_version(connection: &Connection, content: &ContentStore, parent: i64,
    kind: &str, metadata: &BTreeMap<String, Value>, scope: &Scope, digest: &str, size: u64) -> Result<()> {
    if !declared(kind, metadata) { return Ok(()); }
    let mut rows = Vec::with_capacity(128);
    let mut paths = String::new();
    let mut truncated = false;
    let mut consume = |ordinal, entry: Entry| {
        // PostgreSQL keeps some paths as compound tokens. Index their segments
        // alongside the original spelling so filename searches agree with FTS5.
        let segments = entry.path.replace(['/', '\\', '.', '-', '_'], " ");
        for text in [&entry.path, &segments] {
            if paths.len() < TEXT_INDEX_LIMIT_BYTES {
                let remaining = TEXT_INDEX_LIMIT_BYTES - paths.len();
                let mut end = text.len().min(remaining);
                while !text.is_char_boundary(end) { end -= 1; }
                paths.push_str(&text[..end]);
                if paths.len() < TEXT_INDEX_LIMIT_BYTES { paths.push('\n'); }
                truncated |= end < text.len();
            } else { truncated = true; }
            if segments == entry.path { break; }
        }
        if entry.kind == "file" {
            // Failed or unavailable members still have a manifest path, but no
            // retained object to expose as a searchable member.
            let Some(reference) = entry.reference else { return Ok(()); };
            rows.push(json!({"ordinal":ordinal,"path":entry.path,"origin":reference.origin,
                "object":reference.object_id,"version":reference.version_id}));
            if rows.len() == 128 { flush(connection, parent, &mut rows)?; }
        }
        Ok(())
    };
    let file = content.open_file(digest, size)?;
    let mut deserializer = serde_json::Deserializer::from_reader(BufReader::new(file));
    let source_scope = Manifest(&mut consume).deserialize(&mut deserializer)?;
    deserializer.end()?;
    if &source_scope != scope { return Err(Error::Integrity("collection manifest scope differs from its owner".into())); }
    flush(connection, parent, &mut rows)?;
    connection.execute(Sql::new("Index collection paths", "UPDATE search SET body=?2 WHERE rowid=?1", "UPDATE search SET body=$2 WHERE rowid=$1"),
        params![parent, search::projection(&paths).as_ref()])?;
    connection.execute(Sql::new("Collection search coverage",
        "UPDATE versions SET body_index_status='not_indexed',body_indexed_bytes=0,body_index_reason=?2 WHERE seq=?1",
        "UPDATE versions SET body_index_status='not_indexed',body_indexed_bytes=0,body_index_reason=$2 WHERE seq=$1"),
        params![parent, if truncated { "collection_paths_prefix" } else { "collection_paths_only" }])?;
    Ok(())
}

pub(crate) fn rebuild(connection: &Connection, content: &ContentStore) -> Result<()> {
    install(connection)?;
    connection.execute(Sql::new("Rebuild collection memberships", "DELETE FROM collection_members", "DELETE FROM collection_members"), [])?;
    let mut after = 0;
    loop {
        let rows = connection.query(Sql::new("Collection source versions",
            "SELECT v.seq,o.kind,v.metadata,o.scope,v.sha256,c.size_bytes FROM versions v JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id JOIN contents c ON c.sha256=v.sha256 WHERE v.seq>?1 AND o.kind='material' AND json_extract(v.metadata,'$.collection.schema_version')=1 ORDER BY v.seq LIMIT 32",
            "SELECT v.seq,o.kind,v.metadata,o.scope,v.sha256,c.size_bytes FROM versions v JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id JOIN contents c ON c.sha256=v.sha256 WHERE v.seq>$1 AND o.kind='material' AND v.metadata::jsonb#>>'{collection,schema_version}'='1' ORDER BY v.seq LIMIT 32"), [after])?;
        if rows.is_empty() { break; }
        for row in rows {
            after = row.get(0)?;
            index_version(connection, content, after, &row.get::<_, String>(1)?,
                &serde_json::from_str(&row.get::<_, String>(2)?)?,
                &serde_json::from_str(&row.get::<_, String>(3)?)?,
                &row.get::<_, String>(4)?, row.get(5)?)?;
        }
    }
    Ok(())
}

fn parameter(pg: bool, index: usize) -> String { format!("{}{index}", if pg { "$" } else { "?" }) }
fn latest(version: &str, cut: &str) -> String {
    format!("{version}.revision=(SELECT MAX(cw.revision) FROM versions cw WHERE cw.origin={version}.origin AND cw.object_id={version}.object_id AND cw.seq<={cut})")
}
fn member_match(version: &str) -> String {
    format!("cm.target_origin={version}.origin AND cm.target_object={version}.object_id AND cm.target_version={version}.version_id")
}
fn archive_declared(pg: bool, owner: &str, version: &str) -> String {
    let metadata = format!("{version}.metadata");
    let schema = category::json(&metadata, &["collection", "schema_version"], pg);
    let archive = category::json(&metadata, &["archive_ref"], pg);
    let one = if pg { "'1'" } else { "1" };
    format!("({owner}.kind='material' AND COALESCE({schema}={one},1=0) AND {archive} IS NOT NULL)")
}

/// Follow exact archive/member lineage at one catalog cut. UNION deduplicates
/// retained version identities, so cycles terminate without creating a root.
pub(crate) fn archive_source_at(pg: bool, owner: &str, version: &str, scope: usize, through: usize, history: &str) -> String {
    let cut = parameter(pg, through);
    let archive = |value: &str, field| category::json(&format!("{value}.metadata"), &["archive_ref", field], pg);
    let next = |field| format!("CASE WHEN lineage_owner.kind='collection_member' THEN lineage_parent.{field} ELSE {} END", archive("lineage_source", field));
    let seeded = ["origin", "object_id", "version_id"].map(|field|
        format!("av.{field}={}", archive(version, field))).join(" AND ");
    let step = ["origin", "object_id", "version_id"].map(|field|
        format!("lineage_next.{field}={}", next(field))).join(" AND ");
    let is_archive = archive_declared(pg, owner, version);
    let source_archive = archive_declared(pg, "lineage_owner", "lineage_source");
    let root_archive = archive_declared(pg, "root_owner", "root_version");
    format!("({history} OR CASE WHEN {is_archive} THEN EXISTS (
        WITH RECURSIVE source_chain(seq) AS (
            SELECT av.seq FROM versions av JOIN objects ao ON ao.origin=av.origin AND ao.object_id=av.object_id
            WHERE {seeded} AND av.seq<={cut} AND {}
            UNION
            SELECT lineage_next.seq FROM source_chain chain
            JOIN versions lineage_source ON lineage_source.seq=chain.seq
            JOIN objects lineage_owner ON lineage_owner.origin=lineage_source.origin AND lineage_owner.object_id=lineage_source.object_id
            LEFT JOIN collection_members cm ON lineage_owner.kind='collection_member' AND cm.target_origin=lineage_source.origin AND cm.target_object=lineage_source.object_id AND cm.target_version=lineage_source.version_id
            LEFT JOIN versions lineage_parent ON lineage_parent.seq=cm.parent_seq
            JOIN versions lineage_next ON {step}
            JOIN objects next_owner ON next_owner.origin=lineage_next.origin AND next_owner.object_id=lineage_next.object_id
            WHERE lineage_next.seq<={cut} AND {}
              AND ((lineage_owner.kind='collection_member' AND {}) OR ({source_archive} AND {}))
        )
        SELECT 1 FROM source_chain chain JOIN versions root_version ON root_version.seq=chain.seq
        JOIN objects root_owner ON root_owner.origin=root_version.origin AND root_owner.object_id=root_version.object_id
        WHERE root_owner.kind!='collection_member' AND NOT {root_archive} AND {}
    ) ELSE 1=1 END)", category::visible(pg, "ao", scope), category::visible(pg, "next_owner", scope),
        latest("lineage_parent", &cut), latest("lineage_source", &cut), latest("root_version", &cut))
}

pub(crate) fn visible_member(pg: bool, version: &str, scope: usize, through: usize, history: &str) -> String {
    let cut = parameter(pg, through);
    format!("EXISTS(SELECT 1 FROM collection_members cm JOIN versions cv ON cv.seq=cm.parent_seq
        JOIN objects co ON co.origin=cv.origin AND co.object_id=cv.object_id
        WHERE {} AND cv.seq<={cut} AND {} AND ({history} OR {}) AND {})",
        member_match(version), category::visible(pg, "co", scope), latest("cv", &cut),
        archive_source_at(pg, "co", "cv", scope, through, history))
}

/// Match any visible parent category before page limits, not only the first
/// location selected for display. Parsed objects resolve their pinned member.
pub(crate) fn category_match(pg: bool, scope: usize, through: usize, selected: usize, history: &str, allow_raw: bool) -> String {
    let cut = parameter(pg, through);
    let selected = format!("{}{}", parameter(pg, selected), if pg { "::text" } else { "" });
    let source = |field| {
        let part = category::json("v.metadata", &["material_ref", field], pg);
        let parsed = category::json("v.sources", &["0", "ref", field], pg);
        format!("CASE WHEN o.kind='representation_part' THEN {part} WHEN o.kind='representation' THEN {parsed} ELSE v.{field} END")
    };
    let raw = if allow_raw { "o.kind='collection_member'".to_owned() } else { format!("(o.kind='collection_member' AND {}='collection_member')", parameter(pg, 2)) };
    let identity = material_identity::join(pg, "co", "cv", "cmi", scope, through);
    format!("(({raw} OR o.kind IN ('representation','representation_part')) AND EXISTS (
        SELECT 1 FROM collection_members cm JOIN versions cv ON cv.seq=cm.parent_seq
        JOIN objects co ON co.origin=cv.origin AND co.object_id=cv.object_id {identity}
        WHERE cm.target_origin={} AND cm.target_object={} AND cm.target_version={}
          AND cv.seq<={cut} AND {} AND ({history} OR {}) AND {} AND ({}) LIKE {selected}))",
        source("origin"), source("object_id"), source("version_id"), category::visible(pg, "co", scope),
        latest("cv", &cut), archive_source_at(pg, "co", "cv", scope, through, history),
        category::expression(pg, "co", "cv", "cmi"))
}

pub(crate) fn annotate(connection: &Connection, items: &mut [Value], scope: ReadScope<'_>, through: i64,
                      selected: Option<&str>, include_history: bool) -> Result<()> {
    let requested = items.iter().enumerate().filter_map(|(position, item)| {
        let reference = match item["kind"].as_str()? {
            "collection_member" => item["ref"].clone(),
            "representation_part" => item["metadata"]["material_ref"].clone(),
            "representation" => item["sources"][0]["ref"].clone(),
            _ => return None,
        };
        Some(json!({"position":position,"ref":reference}))
    }).collect::<Vec<_>>();
    if requested.is_empty() { return Ok(()); }
    let query = |pg| {
        let cut = parameter(pg, 3);
        let visible = category::visible(pg, "co", 2);
        let identity = material_identity::join(pg, "co", "cv", "cmi", 2, 3);
        let category = category::expression(pg, "co", "cv", "cmi");
        let current = format!("({} AND {})", latest("cv", &cut), archive_source_at(pg, "co", "cv", 2, 3, "1=0"));
        let (inputs, position, target) = if pg {
            ("jsonb_array_elements(($1::text)::jsonb) requested", "(requested.value->>'position')::bigint", "requested.value->'ref'")
        } else { ("json_each(?1) requested", "json_extract(requested.value,'$.position')", "json_extract(requested.value,'$.ref')") };
        let reference = |field| category::json(target, &[field], pg);
        let selected = format!("{}{}", parameter(pg, 4), if pg { "::text" } else { "" });
        let history = if pg { "$5::boolean" } else { "?5=1" };
        format!("WITH candidates AS (SELECT {position} AS position,cv.seq,cv.origin,cv.object_id,cv.version_id,
            cv.title,co.scope,cm.path,{category} AS category,CASE WHEN {current} THEN 1 ELSE 0 END AS is_current,
            ROW_NUMBER() OVER(PARTITION BY {position},cv.origin,cv.object_id,cm.path ORDER BY cv.seq DESC) AS path_version
            FROM {inputs} JOIN collection_members cm ON cm.target_origin={} AND cm.target_object={} AND cm.target_version={}
            JOIN versions cv ON cv.seq=cm.parent_seq JOIN objects co ON co.origin=cv.origin AND co.object_id=cv.object_id {identity}
            WHERE cv.seq<={cut} AND {visible} AND ({history} OR {current}) AND ({selected} IS NULL OR ({category}) LIKE {selected})),
            ranked AS (SELECT *,ROW_NUMBER() OVER(PARTITION BY position ORDER BY is_current DESC,seq DESC,path) AS rank,
                COUNT(*) OVER(PARTITION BY position) AS count FROM candidates WHERE path_version=1)
            SELECT position,origin,object_id,version_id,title,scope,path,category,count FROM ranked WHERE rank=1 ORDER BY position",
            reference("origin"), reference("object_id"), reference("version_id"))
    };
    let rows = connection.query(Sql::new("Collection locations", &query(false), &query(true)),
        params![serde_json::to_string(&requested)?, scope.key()?, through, selected, include_history])?;
    for row in rows {
        let position: usize = row.get(0)?;
        items[position]["collection_location"] = json!({"collection_ref":ObjectRef{origin:row.get(1)?,object_id:row.get(2)?,version_id:row.get(3)?},
            "collection_title":row.get::<_,String>(4)?,"scope":serde_json::from_str::<Value>(&row.get::<_,String>(5)?)?,"path":row.get::<_,String>(6)?});
        items[position]["collection_location_count"] = json!(row.get::<_,u64>(8)?);
        if let Some(category) = row.get::<_,Option<String>>(7)? { items[position]["category"] = json!(category); }
    }
    Ok(())
}

impl crate::Store {
    /// Read the retained manifest's member projection; previous_version selects
    /// its preceding collection/source version, never today's mutable head.
    pub fn collection_members(&self, requested: &ObjectRef, scope: ReadScope<'_>, through: Option<u64>,
        previous_version: bool, cursor: Option<&str>, limit: usize) -> Result<Value> {
        self.check_storage()?;
        crate::check_limit(limit)?;
        let fingerprint = crate::hash(serde_json::to_vec(&json!(["collection_members",requested,scope,previous_version]))?.as_slice());
        let page = self.cursor_at(cursor, fingerprint, through)?;
        let selected = self.select(std::slice::from_ref(requested), scope, Some(page.through as u64), true, None, None)?;
        let source = selected["items"].as_array().and_then(|items| items.first()).ok_or(Error::NotFound)?;
        if source["kind"] != "material" || source["metadata"]["collection"]["schema_version"] != 1 {
            return Err(Error::Invalid("Select a retained material collection version".into()));
        }
        let reference = if previous_version {
            let rows = self.connection.query(Sql::new("Previous collection version",
                "SELECT origin,object_id,version_id FROM versions WHERE origin=?1 AND object_id=?2 AND seq<=?4 AND revision<(SELECT revision FROM versions WHERE origin=?1 AND version_id=?3) ORDER BY revision DESC LIMIT 1",
                "SELECT origin,object_id,version_id FROM versions WHERE origin=$1 AND object_id=$2 AND seq<=$4 AND revision<(SELECT revision FROM versions WHERE origin=$1 AND version_id=$3) ORDER BY revision DESC LIMIT 1"),
                params![requested.origin,requested.object_id,requested.version_id,page.through])?;
            match rows.first() {
                Some(row) => Some(ObjectRef{origin:row.get(0)?,object_id:row.get(1)?,version_id:row.get(2)?}),
                None => self.previous_archive_collection(source, scope, page.through)?,
            }
        } else { Some(requested.clone()) };
        let Some(reference) = reference else {
            return Ok(json!({"ref":null,"items":[],"next_cursor":null,"source_cut":page.through}));
        };
        let rows = self.connection.query(Sql::new("Collection members page",
            "SELECT cm.ordinal,cm.path,cm.target_origin,cm.target_object,cm.target_version FROM collection_members cm JOIN versions v ON v.seq=cm.parent_seq WHERE v.origin=?1 AND v.object_id=?2 AND v.version_id=?3 AND cm.ordinal>=?4 ORDER BY cm.ordinal LIMIT ?5",
            "SELECT cm.ordinal,cm.path,cm.target_origin,cm.target_object,cm.target_version FROM collection_members cm JOIN versions v ON v.seq=cm.parent_seq WHERE v.origin=$1 AND v.object_id=$2 AND v.version_id=$3 AND cm.ordinal>=$4 ORDER BY cm.ordinal LIMIT $5"),
            params![reference.origin,reference.object_id,reference.version_id,page.after,limit as i64 + 1])?;
        let more = rows.len() > limit;
        let mut after = page.after;
        let mut items = Vec::new();
        for row in rows.into_iter().take(limit) {
            after = row.get::<_,i64>(0)? + 1;
            items.push(json!({"path":row.get::<_,String>(1)?,"ref":ObjectRef{origin:row.get(2)?,object_id:row.get(3)?,version_id:row.get(4)?}}));
        }
        let source_cut = page.through;
        Ok(json!({"ref":reference,"items":items,"next_cursor":crate::next_cursor(page,after,more)?,"source_cut":source_cut}))
    }
    fn previous_archive_collection(&self, source: &Value, scope: ReadScope<'_>, through: i64) -> Result<Option<ObjectRef>> {
        let Some(value) = source["metadata"].get("archive_ref") else { return Ok(None); };
        let archive: ObjectRef = serde_json::from_value(value.clone())?;
        let owner: Scope = serde_json::from_value(source["scope"].clone())?;
        let query = |pg| {
            let cut = parameter(pg, 4);
            let reference = |key| category::json("cv.metadata", &["archive_ref", key], pg);
            let schema = category::json("cv.metadata", &["collection", "schema_version"], pg);
            let one = if pg { "'1'" } else { "1" };
            let same_scope = if pg { "co.scope::jsonb=($6::text)::jsonb" } else { "co.scope=?6" };
            format!("SELECT cv.origin,cv.object_id,cv.version_id FROM versions av
                JOIN objects ao ON ao.origin=av.origin AND ao.object_id=av.object_id
                JOIN relations r ON r.target_origin=av.origin AND r.target_object=av.object_id AND r.target_version=av.version_id AND r.predicate='derived_from'
                JOIN versions cv ON cv.origin=r.origin AND cv.version_id=r.version_id
                JOIN objects co ON co.origin=cv.origin AND co.object_id=cv.object_id
                WHERE av.origin={} AND av.object_id={} AND av.seq<={cut}
                  AND av.revision<(SELECT revision FROM versions WHERE origin={} AND object_id={} AND version_id={} AND seq<={cut})
                  AND cv.seq<={cut} AND co.kind='material' AND {schema}={one} AND {same_scope}
                  AND {}=av.origin AND {}=av.object_id AND {}=av.version_id AND {} AND {}
                ORDER BY av.revision DESC,cv.revision DESC,cv.seq DESC LIMIT 1",
                parameter(pg, 1),parameter(pg, 2),parameter(pg, 1),parameter(pg, 2),parameter(pg, 3),
                reference("origin"),reference("object_id"),reference("version_id"),
                category::visible(pg, "ao", 5),category::visible(pg, "co", 5))
        };
        let rows = self.connection.query(Sql::new("Previous archive collection", &query(false), &query(true)),
            params![archive.origin,archive.object_id,archive.version_id,through,scope.key()?,owner.key()?])?;
        rows.first().map(|row| Ok::<_,Error>(ObjectRef{origin:row.get(0)?,object_id:row.get(1)?,version_id:row.get(2)?})).transpose()
    }
}
