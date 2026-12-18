INSERT INTO objects(origin,object_id,scope,kind,current_version)
SELECT (SELECT value FROM settings WHERE key='origin'),object_id,scope,kind,current_version
FROM objects_v2;
INSERT INTO versions(seq,origin,version_id,object_id,revision,sha256,title,media_type,
                     metadata,sources,created_at_ms,body_index_status,body_indexed_bytes,body_index_reason)
SELECT seq,(SELECT value FROM settings WHERE key='origin'),version_id,object_id,revision,
       sha256,title,media_type,metadata,sources,created_at_ms,body_index_status,body_indexed_bytes,body_index_reason
FROM versions_v2;
INSERT INTO relations(origin,version_id,ordinal,predicate,target_origin,target_object,
                      target_version,conditions,sources)
SELECT (SELECT value FROM settings WHERE key='origin'),version_id,ordinal,predicate,
       target_origin,target_object,target_version,conditions,sources
FROM relations_v2;
DROP TABLE relations_v2;
DROP TABLE versions_v2;
DROP TABLE objects_v2;
