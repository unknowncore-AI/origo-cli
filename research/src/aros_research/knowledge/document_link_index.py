"""Rebuildable lookup information for still-unbound authored document links."""
import json

from ._storage import encoded, scope_filter
from . import document_links
from ..storage.sql import json_text


def prepare(record, path, text, relations):
    return (encoded(record["ref"]), encoded(sorted(document_links.symbols(record, path))),
            sorted(document_links.unresolved_keys(text, relations, record["kind"], path)))


def source(db, key):
    return db.execute("SELECT * FROM knowledge_document_link_sources WHERE key=:key", {"key": key}).fetchone()


def sources(db, keys):
    parameters = {"key_" + str(number): key for number, key in enumerate(keys)}
    if not parameters:
        return {}
    placeholders = ",".join(":" + name for name in parameters)
    rows = db.execute(f"""SELECT key,indexed_ref_json,generation,checked_generation,command_key
        FROM knowledge_document_link_sources WHERE key IN ({placeholders})""", parameters).fetchall()
    return {row["key"]: row for row in rows}


def register(db, key, root, scope, prepared):
    reference, symbols, lookups = prepared
    old = source(db, key)
    if old and old["indexed_ref_json"] == reference and old["symbols_json"] == symbols:
        return
    generation = old["generation"] + 1 if old else 1
    checked = old["checked_generation"] if old and lookups else 0 if lookups else generation
    db.execute("""INSERT INTO knowledge_document_link_sources
        (key,indexed_ref_json,symbols_json,generation,checked_generation)
        VALUES(:key,:ref,:symbols,:generation,:checked) ON CONFLICT(key) DO UPDATE SET
        indexed_ref_json=:ref,symbols_json=:symbols,generation=:generation,checked_generation=:checked""",
        {"key": key, "ref": reference, "symbols": symbols, "generation": generation, "checked": checked})
    db.execute("DELETE FROM knowledge_document_unresolved_links WHERE source_key=:key", {"key": key})
    if lookups:
        db.executemany("""INSERT INTO knowledge_document_unresolved_links(source_key,root,lookup_kind,lookup_key)
            VALUES(:key,:root,:kind,:target)""",
            [{"key": key, "root": root, "kind": kind, "target": target} for kind, target in lookups])
    if old is None or old["symbols_json"] != symbols:
        changed = set(map(tuple, json.loads(symbols)))
        if old:
            changed.update(map(tuple, json.loads(old["symbols_json"])))
        _wake(db, key, root, scope, changed)


def wake_visibility(db, record):
    """Reconsider unresolved links after a registered target's library update."""
    key = encoded([record["ref"]["origin"], record["ref"]["object_id"]])
    with db.transaction(write=True, owner=("knowledge-document", key)):
        binding = db.execute("""SELECT f.root,f.path,l.symbols_json FROM knowledge_document_files f
            LEFT JOIN knowledge_document_link_sources l ON l.key=f.key
            WHERE f.key=:key""", {"key": key}).fetchone()
        if binding is None:
            return
        symbols = document_links.symbols(record, binding["path"])
        if binding["symbols_json"] is not None:
            symbols.update(map(tuple, json.loads(binding["symbols_json"])))
        # A replay can return an earlier object version. Keep current indexed
        # names as well, and never replace the source head with that receipt.
        _wake(db, key, binding["root"], record["scope"], symbols)


def _wake(db, key, root, scope, symbols):
    visible, parameters = scope_filter(db.dialect, "f.scope_json", scope)
    if db.dialect == "postgresql":
        keys = "SELECT value->>0 AS kind,value->>1 AS target FROM jsonb_array_elements(CAST(:symbols AS jsonb))"
    else:
        keys = "SELECT json_extract(value,'$[0]') AS kind,json_extract(value,'$[1]') AS target FROM json_each(:symbols)"
    db.execute(f"""WITH changed AS ({keys})
        UPDATE knowledge_document_link_sources SET generation=generation+1
        WHERE key<>:source AND key IN (
            SELECT l.source_key FROM knowledge_document_unresolved_links l
            JOIN changed c ON c.kind=l.lookup_kind AND c.target=l.lookup_key
            JOIN knowledge_document_files f ON f.key=l.source_key
            WHERE l.root=:root AND {visible})""",
        {**parameters, "source": key, "root": root, "symbols": encoded(sorted(symbols))})


def pending(db, root, limit):
    state = json_text(db.dialect, "f.observation_json", "state")
    return db.execute(f"""SELECT f.* FROM knowledge_document_link_sources l
        JOIN knowledge_document_files f ON f.key=l.key
        WHERE f.root=:root AND f.scope_json IS NOT NULL AND f.file_ref_json IS NOT NULL
        AND (l.generation>l.checked_generation OR l.command_key IS NOT NULL)
        AND ({state} IS NULL OR {state}='synced')
        ORDER BY l.key LIMIT :limit""", {"root": root, "limit": limit}).fetchall()


def acknowledge(db, row):
    with db.transaction(write=True, owner=("knowledge-document", row["key"])):
        db.execute("""UPDATE knowledge_document_link_sources
            SET checked_generation=CASE WHEN checked_generation<:generation THEN :generation ELSE checked_generation END
            WHERE key=:key AND indexed_ref_json=:ref""",
            {"key": row["key"], "ref": row["indexed_ref_json"], "generation": row["generation"]})
