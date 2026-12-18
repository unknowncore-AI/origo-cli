"""Resolve exact memory sources from their existing publication/fork receipts."""
from contextlib import closing
import json

from aros_research.core.run_identity import registered_scope
from aros_research.database import connect
from aros_research.storage.sql import json_text
from .model_view import reference, source_identity


def _same_owner(left, right):
    return all(left.get(key) == right.get(key) for key in ("user_id", "workspace_id"))


def _readable_session(research, scope, session_id):
    session = research.store.one("SELECT scope FROM research_sessions WHERE id=:session", {"session": session_id})
    if session is None:
        return False
    current = json.loads(session["scope"])
    return (_same_owner(current, scope) and (current.get("project_id") == scope.get("project_id")
            or registered_scope(research, session_id, scope)))


def _inherited_publications(research, session_id):
    selection = json_text(research.db.dialect, "payload", "checkpoint", "history_selection")
    saved = research.store.one(f"SELECT {selection} AS selection FROM research_inherited_context WHERE session_id=:session",
                               {"session": session_id})
    publications = []
    if saved and saved["selection"]:
        selection = json.loads(saved["selection"])
        bundles = [selection.get("published_memory"), *selection.get("inherited_publications", [])]
        for bundle in bundles:
            if bundle and bundle.get("status", "published") == "published" and bundle.get("session_id"):
                publications.extend((bundle["session_id"], bundle[key]) for key in ("ref", "dense_ref") if bundle.get(key))
    return publications


def _published_receipt(research, ref, owners):
    target = research.db.target
    target = target.storage.target(target.local_path.with_name("long_memory.sqlite"), "long_memory")
    if target.storage.kind == "sqlite" and not target.local_path.is_file():
        return None
    with closing(connect(target)) as db:
        present = (db.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name='long_memory_jobs'").fetchone()
                   if db.dialect == "sqlite" else db.execute("SELECT to_regclass('long_memory_jobs')").fetchone()[0])
        if not present:
            return None
        values = {f"session{i}": owner for i, owner in enumerate(sorted(owners))}
        parameters = ",".join(f":{key}" for key in values)
        match = " AND ".join(f"{json_text(db.dialect, 'publication_ref', key)}=:{key}"
                             for key in ("origin", "object_id", "version_id"))
        original = json_text(db.dialect, "publication_request", "scope")
        sources = json_text(db.dialect, "publication_request", "sources")
        return db.execute(f"""SELECT {original} AS scope,{sources} AS sources FROM long_memory_jobs
            WHERE session_id IN ({parameters}) AND status='published' AND {match}""", {**values, **ref}).fetchone()


def publication_scope(research, ref, *, scope, session_id):
    """Return an exact published version's proven scope, never a project grant.

    Knowledge's authenticated read adapter can use this only after an ordinary
    scoped read misses. The owning Session keeps its publications after a move;
    a fork keeps only the versions explicitly frozen in its checkpoint.
    """
    if (not session_id or set(ref) != {"origin", "object_id", "version_id"}
            or not _readable_session(research, scope, session_id)):
        return None
    owners = {session_id, *(owner for owner, saved in _inherited_publications(research, session_id) if saved == ref)}
    row = _published_receipt(research, ref, owners)
    if row:
        source_scope = json.loads(row["scope"])
        if _same_owner(source_scope, scope):
            return source_scope
    return None


def inherited_source(research, ref, *, scope, session_id):
    """Allow only raw versions listed by an exactly frozen publication receipt."""
    ref = source_identity(ref)
    if not session_id or not _readable_session(research, scope, session_id):
        return False
    for owner, publication in _inherited_publications(research, session_id):
        if owner != ref.get("session_id"):
            continue
        row = _published_receipt(research, publication, {owner})
        if row and _same_owner(json.loads(row["scope"]), scope) and any(
                ref == saved or ref == reference(saved) for saved in json.loads(row["sources"])):
            return True
    return False
