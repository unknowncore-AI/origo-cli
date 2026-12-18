ALTER TABLE relations RENAME TO relations_v2;
ALTER TABLE versions RENAME TO versions_v2;
ALTER TABLE objects RENAME TO objects_v2;
DROP INDEX objects_scope;
DROP INDEX objects_visibility;
DROP INDEX relation_targets;
