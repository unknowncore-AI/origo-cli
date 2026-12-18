CREATE TABLE IF NOT EXISTS settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS contents(
    sha256 TEXT PRIMARY KEY, size_bytes INTEGER NOT NULL CHECK(size_bytes>=0)
);
CREATE TABLE IF NOT EXISTS objects(
    origin TEXT NOT NULL, object_id TEXT NOT NULL, scope TEXT NOT NULL, kind TEXT NOT NULL,
    current_version TEXT NOT NULL, PRIMARY KEY(origin,object_id)
);
CREATE INDEX IF NOT EXISTS objects_scope ON objects(scope,kind);
CREATE INDEX IF NOT EXISTS objects_visibility ON objects(
    json_extract(scope,'$.user_id'), json_extract(scope,'$.workspace_id'),
    json_extract(scope,'$.project_id')
);
CREATE TABLE IF NOT EXISTS versions(
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    origin TEXT NOT NULL, version_id TEXT NOT NULL, object_id TEXT NOT NULL,
    revision INTEGER NOT NULL, sha256 TEXT NOT NULL REFERENCES contents(sha256),
    title TEXT NOT NULL, media_type TEXT NOT NULL,
    metadata TEXT NOT NULL, sources TEXT NOT NULL, created_at_ms INTEGER NOT NULL,
    body_index_status TEXT NOT NULL CHECK(body_index_status IN ('complete','prefix','not_indexed')),
    body_indexed_bytes INTEGER NOT NULL, body_index_reason TEXT,
    UNIQUE(origin,version_id), UNIQUE(origin,object_id,revision),
    FOREIGN KEY(origin,object_id) REFERENCES objects(origin,object_id)
);
CREATE TABLE IF NOT EXISTS relations(
    origin TEXT NOT NULL, version_id TEXT NOT NULL, ordinal INTEGER NOT NULL,
    predicate TEXT NOT NULL, target_origin TEXT NOT NULL, target_object TEXT NOT NULL,
    target_version TEXT NOT NULL, conditions TEXT NOT NULL, sources TEXT NOT NULL,
    PRIMARY KEY(origin,version_id,ordinal),
    FOREIGN KEY(origin,version_id) REFERENCES versions(origin,version_id)
);
CREATE INDEX IF NOT EXISTS relation_targets ON relations(target_origin,target_object,target_version);
CREATE TABLE IF NOT EXISTS commands(
    command_id TEXT PRIMARY KEY, request_hash TEXT NOT NULL, response TEXT NOT NULL
);
CREATE VIRTUAL TABLE IF NOT EXISTS search USING fts5(title, body, tokenize='unicode61');
