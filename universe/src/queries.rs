//! Domain queries have explicit dialects; neither driver rewrites SQL.
use std::sync::OnceLock;

/// Locate exact content without loading scientific metadata or derived views.
pub(crate) fn content_records() -> aros_storage::Sql<'static> {
    static SQL: OnceLock<(String, String)> = OnceLock::new();
    let (sqlite, postgres) = SQL.get_or_init(|| {
        let build = |pg| {
            let (requested, ordinal) = if pg {
                ("jsonb_array_elements(($1::text)::jsonb) WITH ORDINALITY requested(value,ordinal)",
                 "requested.ordinal")
            } else {
                ("json_each(?1) requested", "requested.key")
            };
            let field = |name| crate::category::json("requested.value", &[name], pg);
            format!("SELECT v.sha256,c.size_bytes FROM {requested}
                JOIN versions v ON v.origin={} AND v.object_id={} AND v.version_id={}
                JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id
                JOIN contents c ON c.sha256=v.sha256
                WHERE {} ORDER BY {ordinal}",
                field("origin"), field("object_id"), field("version_id"),
                crate::category::visible(pg, "o", 2))
        };
        (build(false), build(true))
    });
    aros_storage::Sql::new("Universe content locations", sqlite, postgres)
}

/// Scope the indexed document before decoding its body for relevance scoring.
/// Do not filter by kind or currentness here: a visible neutral overview can
/// supply the score of an original through the existing identity selection.
pub(crate) fn search_scope(pg: bool, scope: usize) -> String {
    format!("EXISTS(SELECT 1 FROM versions scored_version
        JOIN objects scored_owner ON scored_owner.origin=scored_version.origin
          AND scored_owner.object_id=scored_version.object_id
        WHERE scored_version.seq=search.rowid AND {})",
        crate::category::visible(pg, "scored_owner", scope))
}

#[derive(Clone, Copy)]
pub(crate) enum QueryId {
    WriterLock,
    Origin,
    Replay,
    ObjectRevision,
    InsertContent,
    UpsertHead,
    InsertVersion,
    InsertSearch,
    InsertRelation,
    InsertCommand,
    Record,
    Records,
    Find,
    FindText,
    IndexCoverage,
    ObjectVisible,
    History,
    Related,
    RelatedIncident,
    Watermark,
    RelationRows,
    ImportOwner,
    ImportVersion,
    RevisionExists,
    ContentSize,
    InsertObject,
    AdvanceImportedHead,
}

impl QueryId {
    pub(crate) const fn sql(self) -> aros_storage::Sql<'static> {
        let (sqlite, postgres) = match self {
            Self::WriterLock => (
                "SELECT 1",
                "SELECT 1::bigint FROM pg_advisory_xact_lock(hashtextextended(current_schema(),0))",
            ),
            Self::Origin => (
                "SELECT value FROM settings WHERE key='origin'",
                "SELECT value FROM settings WHERE key='origin'",
            ),
            Self::Replay => (
                "SELECT request_hash,response FROM commands WHERE command_id=?1",
                "SELECT request_hash,response FROM commands WHERE command_id=$1",
            ),
            Self::ObjectRevision => (
                "SELECT o.scope,o.kind,o.current_version,v.revision FROM objects o JOIN versions v ON v.origin=o.origin AND v.version_id=o.current_version WHERE o.object_id=?1 AND o.origin=?2",
                "SELECT o.scope,o.kind,o.current_version,v.revision FROM objects o JOIN versions v ON v.origin=o.origin AND v.version_id=o.current_version WHERE o.object_id=$1 AND o.origin=$2",
            ),
            Self::InsertContent => (
                "INSERT INTO contents(sha256,size_bytes) VALUES(?1,?2) ON CONFLICT(sha256) DO NOTHING",
                "INSERT INTO contents(sha256,size_bytes) VALUES($1,$2) ON CONFLICT(sha256) DO NOTHING",
            ),
            Self::UpsertHead => (
                "INSERT INTO objects(origin,object_id,scope,kind,current_version) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(origin,object_id) DO UPDATE SET current_version=excluded.current_version",
                "INSERT INTO objects(origin,object_id,scope,kind,current_version) VALUES($1,$2,$3,$4,$5) ON CONFLICT(origin,object_id) DO UPDATE SET current_version=excluded.current_version",
            ),
            Self::InsertVersion => (
                "INSERT INTO versions(origin,version_id,object_id,revision,sha256,title,media_type,metadata,sources,created_at_ms,body_index_status,body_indexed_bytes,body_index_reason) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13) RETURNING seq",
                "INSERT INTO versions(origin,version_id,object_id,revision,sha256,title,media_type,metadata,sources,created_at_ms,body_index_status,body_indexed_bytes,body_index_reason) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13) RETURNING seq",
            ),
            Self::InsertSearch => (
                "INSERT INTO search(rowid,title,body) VALUES(?1,?2,?3)",
                "INSERT INTO search(rowid,title,body) VALUES($1,$2,$3)",
            ),
            Self::InsertRelation => (
                "INSERT INTO relations(origin,version_id,ordinal,predicate,target_origin,target_object,target_version,conditions,sources) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                "INSERT INTO relations(origin,version_id,ordinal,predicate,target_origin,target_object,target_version,conditions,sources) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)",
            ),
            Self::InsertCommand => (
                "INSERT INTO commands(command_id,request_hash,response) VALUES(?1,?2,?3)",
                "INSERT INTO commands(command_id,request_hash,response) VALUES($1,$2,$3)",
            ),
            Self::Record => (
                "SELECT o.kind,v.revision,v.sha256,v.title,v.media_type,v.metadata,v.sources,v.created_at_ms,c.size_bytes,o.scope,v.body_index_status,v.body_indexed_bytes,v.body_index_reason,{category},mi.metadata,mi.origin,mi.object_id,mi.version_id,COALESCE(mi.origin,ni.origin),COALESCE(mi.object_id,ni.object_id),COALESCE(mi.version_id,ni.version_id),{library_projection} FROM versions v JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id JOIN contents c ON c.sha256=v.sha256 {identity_join} {neutral_join} {library_join} WHERE v.version_id=?1 AND v.object_id=?2 AND v.origin=?4 AND json_extract(o.scope,'$.user_id')=json_extract(?3,'$.user_id') AND json_extract(o.scope,'$.workspace_id')=json_extract(?3,'$.workspace_id') AND (CASE WHEN json_extract(?3,'$.exact_scope')=1 THEN json_extract(o.scope,'$.project_id') IS json_extract(?3,'$.project_id') ELSE (json_extract(?3,'$.project_id') IS NULL OR json_extract(o.scope,'$.project_id') IS NULL OR json_extract(o.scope,'$.project_id')=json_extract(?3,'$.project_id')) END)",
                "SELECT o.kind,v.revision,v.sha256,v.title,v.media_type,v.metadata,v.sources,v.created_at_ms,c.size_bytes,o.scope,v.body_index_status,v.body_indexed_bytes,v.body_index_reason,{category},mi.metadata,mi.origin,mi.object_id,mi.version_id,COALESCE(mi.origin,ni.origin),COALESCE(mi.object_id,ni.object_id),COALESCE(mi.version_id,ni.version_id),{library_projection} FROM versions v JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id JOIN contents c ON c.sha256=v.sha256 {identity_join} {neutral_join} {library_join} WHERE v.version_id=$1 AND v.object_id=$2 AND v.origin=$4 AND o.scope::jsonb->>'user_id'=($3::text)::jsonb->>'user_id' AND o.scope::jsonb->>'workspace_id'=($3::text)::jsonb->>'workspace_id' AND (CASE WHEN ($3::text)::jsonb->>'exact_scope'='true' THEN o.scope::jsonb->>'project_id' IS NOT DISTINCT FROM ($3::text)::jsonb->>'project_id' ELSE (($3::text)::jsonb->>'project_id' IS NULL OR o.scope::jsonb->>'project_id' IS NULL OR o.scope::jsonb->>'project_id'=($3::text)::jsonb->>'project_id') END)",
            ),
            Self::Records => (
                "SELECT o.kind,v.revision,v.sha256,v.title,v.media_type,v.metadata,v.sources,v.created_at_ms,c.size_bytes,o.scope,v.body_index_status,v.body_indexed_bytes,v.body_index_reason,{category},mi.metadata,mi.origin,mi.object_id,mi.version_id,COALESCE(mi.origin,ni.origin),COALESCE(mi.object_id,ni.object_id),COALESCE(mi.version_id,ni.version_id),{library_projection} FROM json_each(?1) requested JOIN versions v ON v.origin=json_extract(requested.value,'$.origin') AND v.object_id=json_extract(requested.value,'$.object_id') AND v.version_id=json_extract(requested.value,'$.version_id') JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id JOIN contents c ON c.sha256=v.sha256 {identity_join} {neutral_join} {library_join} WHERE json_extract(o.scope,'$.user_id')=json_extract(?2,'$.user_id') AND json_extract(o.scope,'$.workspace_id')=json_extract(?2,'$.workspace_id') AND (CASE WHEN json_extract(?2,'$.exact_scope')=1 THEN json_extract(o.scope,'$.project_id') IS json_extract(?2,'$.project_id') ELSE (json_extract(?2,'$.project_id') IS NULL OR json_extract(o.scope,'$.project_id') IS NULL OR json_extract(o.scope,'$.project_id')=json_extract(?2,'$.project_id')) END) ORDER BY requested.key",
                "SELECT o.kind,v.revision,v.sha256,v.title,v.media_type,v.metadata,v.sources,v.created_at_ms,c.size_bytes,o.scope,v.body_index_status,v.body_indexed_bytes,v.body_index_reason,{category},mi.metadata,mi.origin,mi.object_id,mi.version_id,COALESCE(mi.origin,ni.origin),COALESCE(mi.object_id,ni.object_id),COALESCE(mi.version_id,ni.version_id),{library_projection} FROM jsonb_array_elements(($1::text)::jsonb) WITH ORDINALITY requested(value,ordinal) JOIN versions v ON v.origin=requested.value->>'origin' AND v.object_id=requested.value->>'object_id' AND v.version_id=requested.value->>'version_id' JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id JOIN contents c ON c.sha256=v.sha256 {identity_join} {neutral_join} {library_join} WHERE o.scope::jsonb->>'user_id'=($2::text)::jsonb->>'user_id' AND o.scope::jsonb->>'workspace_id'=($2::text)::jsonb->>'workspace_id' AND (CASE WHEN ($2::text)::jsonb->>'exact_scope'='true' THEN o.scope::jsonb->>'project_id' IS NOT DISTINCT FROM ($2::text)::jsonb->>'project_id' ELSE (($2::text)::jsonb->>'project_id' IS NULL OR o.scope::jsonb->>'project_id' IS NULL OR o.scope::jsonb->>'project_id'=($2::text)::jsonb->>'project_id') END) ORDER BY requested.ordinal",
            ),
            Self::Find => (
                "SELECT v.seq,v.origin,v.object_id,v.version_id FROM versions v JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id {identity_join} WHERE json_extract(o.scope,'$.user_id')=json_extract(?1,'$.user_id') AND json_extract(o.scope,'$.workspace_id')=json_extract(?1,'$.workspace_id') AND (CASE WHEN json_extract(?1,'$.exact_scope')=1 THEN json_extract(o.scope,'$.project_id') IS json_extract(?1,'$.project_id') ELSE (json_extract(?1,'$.project_id') IS NULL OR json_extract(o.scope,'$.project_id') IS NULL OR json_extract(o.scope,'$.project_id')=json_extract(?1,'$.project_id')) END) AND ((?2 IS NULL AND o.kind!='library_collection') OR o.kind=?2) AND (?7=0 OR ({current_sources})) AND {library_filter} AND {object_id_prefix} AND {archive_current} AND (?6 IS NULL OR ({category}) LIKE ?6 OR {collection_category}) AND v.seq>?3 AND v.seq<=?4 AND v.revision=(SELECT MAX(w.revision) FROM versions w WHERE w.origin=o.origin AND w.object_id=o.object_id AND w.seq<=?4) ORDER BY v.seq LIMIT ?5",
                "SELECT v.seq,v.origin,v.object_id,v.version_id FROM versions v JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id {identity_join} WHERE o.scope::jsonb->>'user_id'=($1::text)::jsonb->>'user_id' AND o.scope::jsonb->>'workspace_id'=($1::text)::jsonb->>'workspace_id' AND (CASE WHEN ($1::text)::jsonb->>'exact_scope'='true' THEN o.scope::jsonb->>'project_id' IS NOT DISTINCT FROM ($1::text)::jsonb->>'project_id' ELSE (($1::text)::jsonb->>'project_id' IS NULL OR o.scope::jsonb->>'project_id' IS NULL OR o.scope::jsonb->>'project_id'=($1::text)::jsonb->>'project_id') END) AND (($2::text IS NULL AND o.kind!='library_collection') OR o.kind=$2) AND (NOT $7::boolean OR ({current_sources})) AND {library_filter} AND {object_id_prefix} AND {archive_current} AND ($6::text IS NULL OR ({category}) LIKE $6 OR {collection_category}) AND v.seq>$3 AND v.seq<=$4 AND v.revision=(SELECT MAX(w.revision) FROM versions w WHERE w.origin=o.origin AND w.object_id=o.object_id AND w.seq<=$4) ORDER BY v.seq LIMIT $5",
            ),
            Self::FindText => (
                "WITH matches AS MATERIALIZED (SELECT rowid,(length(highlight(search,0,char(1),char(2)))-length(title))/2.0 AS th,(length(highlight(search,1,char(1),char(2)))-length(body))/2.0 AS bh,length(body) AS size FROM search WHERE rowid<=?4 AND search MATCH ?5 AND {search_scope}), scores AS (SELECT rowid,CAST((4.0*th/(1.0+th)+bh/(1.0+bh+size/800.0))*1000000 AS INTEGER) AS score FROM matches) SELECT v.seq,v.origin,v.object_id,v.version_id,MAX(COALESCE(vs.score,-1),COALESCE(ids.score,-1)) AS score FROM versions v JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id {identity_join} LEFT JOIN scores vs ON vs.rowid=v.seq LEFT JOIN scores ids ON ids.rowid=mi.seq AND {identity_search} WHERE json_extract(o.scope,'$.user_id')=json_extract(?1,'$.user_id') AND json_extract(o.scope,'$.workspace_id')=json_extract(?1,'$.workspace_id') AND (CASE WHEN json_extract(?1,'$.exact_scope')=1 THEN json_extract(o.scope,'$.project_id') IS json_extract(?1,'$.project_id') ELSE (json_extract(?1,'$.project_id') IS NULL OR json_extract(o.scope,'$.project_id') IS NULL OR json_extract(o.scope,'$.project_id')=json_extract(?1,'$.project_id')) END) AND ((?2 IS NULL AND o.kind!='library_collection') OR o.kind=?2) AND (?8=0 OR ({current_sources})) AND {library_filter} AND {object_id_prefix} AND {archive_current} AND (?7 IS NULL OR ({category}) LIKE ?7 OR {collection_category}) AND ((?10=0 AND v.seq>?3) OR (?10=1 AND (?9 IS NULL OR MAX(COALESCE(vs.score,-1),COALESCE(ids.score,-1))<?9 OR (MAX(COALESCE(vs.score,-1),COALESCE(ids.score,-1))=?9 AND v.seq>?3)))) AND v.seq<=?4 AND v.revision=(SELECT MAX(w.revision) FROM versions w WHERE w.origin=o.origin AND w.object_id=o.object_id AND w.seq<=?4) AND (vs.rowid IS NOT NULL OR ids.rowid IS NOT NULL) ORDER BY CASE WHEN ?10=1 THEN MAX(COALESCE(vs.score,-1),COALESCE(ids.score,-1)) END DESC,v.seq LIMIT ?6",
                "WITH eligible AS MATERIALIZED (
                    SELECT v.seq,v.origin,v.object_id,v.version_id,CASE WHEN {identity_search} THEN mi.seq END AS identity_seq
                    FROM versions v JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id {identity_join}
                    WHERE o.scope::jsonb->>'user_id'=($1::text)::jsonb->>'user_id'
                      AND o.scope::jsonb->>'workspace_id'=($1::text)::jsonb->>'workspace_id'
                      AND (CASE WHEN ($1::text)::jsonb->>'exact_scope'='true'
                        THEN o.scope::jsonb->>'project_id' IS NOT DISTINCT FROM ($1::text)::jsonb->>'project_id'
                        ELSE (($1::text)::jsonb->>'project_id' IS NULL OR o.scope::jsonb->>'project_id' IS NULL
                          OR o.scope::jsonb->>'project_id'=($1::text)::jsonb->>'project_id') END)
                      AND (($2::text IS NULL AND o.kind!='library_collection') OR o.kind=$2)
                      AND (NOT $8::boolean OR ({current_sources})) AND {library_filter}
                      AND {object_id_prefix} AND {archive_current}
                      AND ($7::text IS NULL OR ({category}) LIKE $7 OR {collection_category})
                      AND v.seq<=$4 AND v.revision=(SELECT MAX(w.revision) FROM versions w
                        WHERE w.origin=o.origin AND w.object_id=o.object_id AND w.seq<=$4)),
                    {search_scores}
                    SELECT v.seq,v.origin,v.object_id,v.version_id,GREATEST(COALESCE(vs.score,-1),COALESCE(ids.score,-1)) AS score
                    FROM eligible v LEFT JOIN scores vs ON vs.rowid=v.seq LEFT JOIN scores ids ON ids.rowid=v.identity_seq
                    WHERE ((NOT $10::boolean AND v.seq>$3) OR ($10::boolean AND ($9::bigint IS NULL
                      OR GREATEST(COALESCE(vs.score,-1),COALESCE(ids.score,-1))<$9
                      OR (GREATEST(COALESCE(vs.score,-1),COALESCE(ids.score,-1))=$9 AND v.seq>$3))))
                      AND (vs.rowid IS NOT NULL OR ids.rowid IS NOT NULL)
                    ORDER BY CASE WHEN $10::boolean THEN GREATEST(COALESCE(vs.score,-1),COALESCE(ids.score,-1)) END DESC,v.seq LIMIT $6",
            ),
            Self::IndexCoverage => (
                "SELECT COUNT(*),COALESCE(SUM(CASE WHEN v.body_index_status='complete' THEN 1 ELSE 0 END),0),COALESCE(SUM(CASE WHEN v.body_index_status='prefix' THEN 1 ELSE 0 END),0),COALESCE(SUM(CASE WHEN v.body_index_status='not_indexed' THEN 1 ELSE 0 END),0) FROM versions v JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id {identity_join} WHERE json_extract(o.scope,'$.user_id')=json_extract(?1,'$.user_id') AND json_extract(o.scope,'$.workspace_id')=json_extract(?1,'$.workspace_id') AND (CASE WHEN json_extract(?1,'$.exact_scope')=1 THEN json_extract(o.scope,'$.project_id') IS json_extract(?1,'$.project_id') ELSE (json_extract(?1,'$.project_id') IS NULL OR json_extract(o.scope,'$.project_id') IS NULL OR json_extract(o.scope,'$.project_id')=json_extract(?1,'$.project_id')) END) AND ((?2 IS NULL AND o.kind!='library_collection') OR o.kind=?2) AND (?5=0 OR ({current_sources})) AND {library_filter} AND {object_id_prefix} AND {archive_current} AND (?4 IS NULL OR ({category}) LIKE ?4 OR {collection_category}) AND v.seq<=?3 AND v.revision=(SELECT MAX(w.revision) FROM versions w WHERE w.origin=o.origin AND w.object_id=o.object_id AND w.seq<=?3)",
                "SELECT COUNT(*),COALESCE(SUM(CASE WHEN v.body_index_status='complete' THEN 1 ELSE 0 END),0),COALESCE(SUM(CASE WHEN v.body_index_status='prefix' THEN 1 ELSE 0 END),0),COALESCE(SUM(CASE WHEN v.body_index_status='not_indexed' THEN 1 ELSE 0 END),0) FROM versions v JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id {identity_join} WHERE o.scope::jsonb->>'user_id'=($1::text)::jsonb->>'user_id' AND o.scope::jsonb->>'workspace_id'=($1::text)::jsonb->>'workspace_id' AND (CASE WHEN ($1::text)::jsonb->>'exact_scope'='true' THEN o.scope::jsonb->>'project_id' IS NOT DISTINCT FROM ($1::text)::jsonb->>'project_id' ELSE (($1::text)::jsonb->>'project_id' IS NULL OR o.scope::jsonb->>'project_id' IS NULL OR o.scope::jsonb->>'project_id'=($1::text)::jsonb->>'project_id') END) AND (($2::text IS NULL AND o.kind!='library_collection') OR o.kind=$2) AND (NOT $5::boolean OR ({current_sources})) AND {library_filter} AND {object_id_prefix} AND {archive_current} AND ($4::text IS NULL OR ({category}) LIKE $4 OR {collection_category}) AND v.seq<=$3 AND v.revision=(SELECT MAX(w.revision) FROM versions w WHERE w.origin=o.origin AND w.object_id=o.object_id AND w.seq<=$3)",
            ),
            Self::ObjectVisible => (
                "SELECT EXISTS(SELECT 1 FROM objects o WHERE o.object_id=?1 AND o.origin=?3 AND json_extract(o.scope,'$.user_id')=json_extract(?2,'$.user_id') AND json_extract(o.scope,'$.workspace_id')=json_extract(?2,'$.workspace_id') AND (CASE WHEN json_extract(?2,'$.exact_scope')=1 THEN json_extract(o.scope,'$.project_id') IS json_extract(?2,'$.project_id') ELSE (json_extract(?2,'$.project_id') IS NULL OR json_extract(o.scope,'$.project_id') IS NULL OR json_extract(o.scope,'$.project_id')=json_extract(?2,'$.project_id')) END))",
                "SELECT EXISTS(SELECT 1 FROM objects o WHERE o.object_id=$1 AND o.origin=$3 AND o.scope::jsonb->>'user_id'=($2::text)::jsonb->>'user_id' AND o.scope::jsonb->>'workspace_id'=($2::text)::jsonb->>'workspace_id' AND (CASE WHEN ($2::text)::jsonb->>'exact_scope'='true' THEN o.scope::jsonb->>'project_id' IS NOT DISTINCT FROM ($2::text)::jsonb->>'project_id' ELSE (($2::text)::jsonb->>'project_id' IS NULL OR o.scope::jsonb->>'project_id' IS NULL OR o.scope::jsonb->>'project_id'=($2::text)::jsonb->>'project_id') END))",
            ),
            Self::History => (
                "SELECT revision,origin,object_id,version_id FROM versions WHERE object_id=?1 AND (?2=0 OR revision<?2) AND seq<=?3 AND origin=?5 ORDER BY revision DESC LIMIT ?4",
                "SELECT revision,origin,object_id,version_id FROM versions WHERE object_id=$1 AND ($2::bigint=0 OR revision<$2) AND seq<=$3 AND origin=$5 ORDER BY revision DESC LIMIT $4",
            ),
            Self::Related => (
                "SELECT ordinal,predicate,target_origin,target_object,target_version,conditions,sources FROM relations WHERE version_id=?1 AND ordinal>=?2 AND (?3 IS NULL OR predicate=?3) AND origin=?5 ORDER BY ordinal LIMIT ?4",
                "SELECT ordinal,predicate,target_origin,target_object,target_version,conditions,sources FROM relations WHERE version_id=$1 AND ordinal>=$2 AND ($3::text IS NULL OR predicate=$3) AND origin=$5 ORDER BY ordinal LIMIT $4",
            ),
            Self::RelatedIncident => (
                "SELECT v.seq,r.ordinal,r.origin,v.object_id,r.version_id,r.predicate,r.target_origin,r.target_object,r.target_version,r.conditions,r.sources FROM relations r JOIN versions v ON v.origin=r.origin AND v.version_id=r.version_id JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id WHERE ((?10='both' AND r.origin=?1 AND r.version_id=?3) OR (r.target_origin=?1 AND r.target_object=?2 AND ((?11 IS NULL AND r.target_version=?3) OR (?11 IS NOT NULL AND EXISTS(SELECT 1 FROM versions target WHERE target.origin=r.target_origin AND target.object_id=r.target_object AND target.version_id=r.target_version AND target.revision<=?11))))) AND (v.seq>?4 OR (v.seq=?4 AND r.ordinal>=?5)) AND v.seq<=?6 AND (?7 IS NULL OR r.predicate=?7) AND json_extract(o.scope,'$.user_id')=json_extract(?8,'$.user_id') AND json_extract(o.scope,'$.workspace_id')=json_extract(?8,'$.workspace_id') AND (CASE WHEN json_extract(?8,'$.exact_scope')=1 THEN json_extract(o.scope,'$.project_id') IS json_extract(?8,'$.project_id') ELSE (json_extract(?8,'$.project_id') IS NULL OR json_extract(o.scope,'$.project_id') IS NULL OR json_extract(o.scope,'$.project_id')=json_extract(?8,'$.project_id')) END) ORDER BY v.seq,r.ordinal LIMIT ?9",
                "SELECT v.seq,r.ordinal,r.origin,v.object_id,r.version_id,r.predicate,r.target_origin,r.target_object,r.target_version,r.conditions,r.sources FROM relations r JOIN versions v ON v.origin=r.origin AND v.version_id=r.version_id JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id WHERE (($10::text='both' AND r.origin=$1 AND r.version_id=$3) OR (r.target_origin=$1 AND r.target_object=$2 AND (($11::bigint IS NULL AND r.target_version=$3) OR ($11::bigint IS NOT NULL AND EXISTS(SELECT 1 FROM versions target WHERE target.origin=r.target_origin AND target.object_id=r.target_object AND target.version_id=r.target_version AND target.revision<=$11))))) AND (v.seq>$4 OR (v.seq=$4 AND r.ordinal>=$5)) AND v.seq<=$6 AND ($7::text IS NULL OR r.predicate=$7) AND o.scope::jsonb->>'user_id'=($8::text)::jsonb->>'user_id' AND o.scope::jsonb->>'workspace_id'=($8::text)::jsonb->>'workspace_id' AND (CASE WHEN ($8::text)::jsonb->>'exact_scope'='true' THEN o.scope::jsonb->>'project_id' IS NOT DISTINCT FROM ($8::text)::jsonb->>'project_id' ELSE (($8::text)::jsonb->>'project_id' IS NULL OR o.scope::jsonb->>'project_id' IS NULL OR o.scope::jsonb->>'project_id'=($8::text)::jsonb->>'project_id') END) ORDER BY v.seq,r.ordinal LIMIT $9",
            ),
            Self::Watermark => (
                "SELECT COALESCE(MAX(seq),0) FROM versions",
                "SELECT COALESCE(MAX(seq),0) FROM versions",
            ),
            Self::RelationRows => (
                "SELECT predicate,target_origin,target_object,target_version,conditions,sources FROM relations WHERE origin=?1 AND version_id=?2 ORDER BY ordinal",
                "SELECT predicate,target_origin,target_object,target_version,conditions,sources FROM relations WHERE origin=$1 AND version_id=$2 ORDER BY ordinal",
            ),
            Self::ImportOwner => (
                "SELECT scope,kind FROM objects WHERE origin=?1 AND object_id=?2",
                "SELECT scope,kind FROM objects WHERE origin=$1 AND object_id=$2",
            ),
            Self::ImportVersion => (
                "SELECT object_id FROM versions WHERE origin=?1 AND version_id=?2",
                "SELECT object_id FROM versions WHERE origin=$1 AND version_id=$2",
            ),
            Self::RevisionExists => (
                "SELECT EXISTS(SELECT 1 FROM versions WHERE origin=?1 AND object_id=?2 AND revision=?3)",
                "SELECT EXISTS(SELECT 1 FROM versions WHERE origin=$1 AND object_id=$2 AND revision=$3)",
            ),
            Self::ContentSize => (
                "SELECT size_bytes FROM contents WHERE sha256=?1",
                "SELECT size_bytes FROM contents WHERE sha256=$1",
            ),
            Self::InsertObject => (
                "INSERT INTO objects(origin,object_id,scope,kind,current_version) VALUES(?1,?2,?3,?4,?5)",
                "INSERT INTO objects(origin,object_id,scope,kind,current_version) VALUES($1,$2,$3,$4,$5)",
            ),
            Self::AdvanceImportedHead => (
                "UPDATE objects SET current_version=(SELECT version_id FROM versions WHERE origin=?1 AND object_id=?2 ORDER BY revision DESC LIMIT 1) WHERE origin=?1 AND object_id=?2",
                "UPDATE objects SET current_version=(SELECT version_id FROM versions WHERE origin=$1 AND object_id=$2 ORDER BY revision DESC LIMIT 1) WHERE origin=$1 AND object_id=$2",
            ),
        };
        aros_storage::Sql::new("Universe catalog", sqlite, postgres)
    }

    pub(crate) fn category_sql(self, classify: bool, current: bool) -> aros_storage::Sql<'static> {
        let raw = self.sql();
        let (sqlite, postgres) = (raw.sqlite, raw.postgres);
        static RECORD: [OnceLock<(String, String)>; 4] = [const { OnceLock::new() }; 4];
        static RECORDS: [OnceLock<(String, String)>; 4] = [const { OnceLock::new() }; 4];
        static FIND: [OnceLock<(String, String)>; 4] = [const { OnceLock::new() }; 4];
        static FIND_TEXT: [OnceLock<(String, String)>; 4] = [const { OnceLock::new() }; 4];
        static COVERAGE: [OnceLock<(String, String)>; 4] = [const { OnceLock::new() }; 4];
        let cache = match self {
            Self::Record => &RECORD,
            Self::Records => &RECORDS,
            Self::Find => &FIND,
            Self::FindText => &FIND_TEXT,
            Self::IndexCoverage => &COVERAGE,
            _ => return aros_storage::Sql::new("Universe catalog", sqlite, postgres),
        };
        let cache = &cache[usize::from(classify) * 2 + usize::from(current)];
        let (scope, through) = match self {
            Self::Record => (3, 5),
            Self::Records => (2, 3),
            Self::IndexCoverage => (1, 3),
            _ => (1, 4),
        };
        let expression = |pg| {
            if !classify {
                "NULL".into()
            } else if matches!(self, Self::Record | Self::Records) {
                crate::category::expression(pg, "o", "v", "mi")
            } else {
                crate::category::selection(pg, through)
            }
        };
        let identity_join = |pg| {
            if classify || matches!(self, Self::FindText | Self::Record | Self::Records) {
                crate::material_identity::join(pg, "o", "v", "mi", scope, through)
            } else {
                String::new()
            }
        };
        let current_source = |pg| {
            if current {
                crate::category::current_source(pg, through)
            } else {
                "1=0".into()
            }
        };
        let neutral_join = |pg| {
            if matches!(self, Self::Record | Self::Records) {
                crate::material_identity::parsed_join(pg, "ni", scope, through)
            } else { String::new() }
        };
        let collection_category = |pg| {
            if !classify || matches!(self, Self::Record | Self::Records) { return "1=0".to_owned(); }
            let selected = match self { Self::Find => 6, Self::FindText => 7, _ => 4 };
            crate::collections::category_match(pg, scope, through, selected,
                if current { "1=0" } else { "1=1" }, matches!(self, Self::FindText))
        };
        let library_filter = |pg| match self {
            Self::Find => crate::library::selection(pg, "o", "v", scope, 8),
            Self::FindText => crate::library::selection(pg, "o", "v", scope, 11),
            Self::IndexCoverage => crate::library::selection(pg, "o", "v", scope, 6),
            _ => String::new(),
        };
        let object_id_prefix = |pg| {
            let parameter = match self { Self::Find => 9, Self::FindText => 12, Self::IndexCoverage => 7, _ => return String::new() };
            if pg {
                format!("(${parameter}::text IS NULL OR left(o.object_id,length(${parameter}::text))=${parameter}::text)")
            } else {
                format!("(?{parameter} IS NULL OR substr(o.object_id,1,length(?{parameter}))=?{parameter})")
            }
        };
        let (sqlite, postgres) = cache.get_or_init(|| {
            (
                sqlite
                    .replace("{category}", &expression(false))
                    .replace("{collection_category}", &collection_category(false))
                    .replace("{current_sources}", &current_source(false))
                    .replace("{archive_current}", &crate::collections::archive_source_at(false, "o", "v", scope, through, "1=0"))
                    .replace("{identity_join}", &identity_join(false))
                    .replace("{neutral_join}", &neutral_join(false))
                    .replace("{library_join}", &crate::library::join("o"))
                    .replace("{library_projection}", crate::library::projection(false))
                    .replace("{library_filter}", &library_filter(false))
                    .replace("{object_id_prefix}", &object_id_prefix(false))
                    .replace("{identity_search}", &crate::material_identity::has_identity(false, "mi"))
                    .replace("{search_scope}", &search_scope(false, scope)),
                postgres
                    .replace("{category}", &expression(true))
                    .replace("{collection_category}", &collection_category(true))
                    .replace("{current_sources}", &current_source(true))
                    .replace("{archive_current}", &crate::collections::archive_source_at(true, "o", "v", scope, through, "1=0"))
                    .replace("{identity_join}", &identity_join(true))
                    .replace("{neutral_join}", &neutral_join(true))
                    .replace("{library_join}", &crate::library::join("o"))
                    .replace("{library_projection}", crate::library::projection(true))
                    .replace("{library_filter}", &library_filter(true))
                    .replace("{object_id_prefix}", &object_id_prefix(true))
                    .replace("{identity_search}", &crate::material_identity::has_identity(true, "mi"))
                    .replace("{search_scope}", &search_scope(true, scope)),
            )
        });
        aros_storage::Sql::new("Universe catalog", sqlite, postgres)
    }
}
