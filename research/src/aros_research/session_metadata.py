"""Session labels/visibility, with human edits taking precedence over initial names.

Construct SessionMetadata(service) outside a transaction. Snapshot integration:
session.update(metadata.get(session_id)). For the existing bounded Session list,
add LIST_COLUMNS to SELECT and LIST_JOIN after the Session/goal joins, then add
listing_condition(archive) before ORDER/LIMIT; title search uses TITLE_SQL.
Convert the SQL `archived` projection to bool at the product boundary.
"""
from copy import deepcopy

from .core.store import now
from .ttcs import Conflict


LIST_JOIN = "LEFT JOIN research_session_metadata sm ON sm.session_id=s.id"
TITLE_SQL = "COALESCE(sm.title,s.original_goal)"
LIST_COLUMNS = f"""{TITLE_SQL} AS title, (sm.archived_at IS NOT NULL) AS archived,
 sm.archived_at, COALESCE(sm.revision,0) AS metadata_revision,
 COALESCE(sm.updated_at,s.created_at) AS metadata_updated_at"""


def listing_condition(archive="active"):
    """SQL for the same `s`/`sm` aliases as LIST_JOIN, before cursor pagination."""
    conditions = {"active": "sm.archived_at IS NULL", "archived": "sm.archived_at IS NOT NULL", "all": "1=1"}
    if not isinstance(archive, str) or archive not in conditions:
        raise ValueError("archive must be active, archived or all")
    return conditions[archive]


class SessionMetadata:
    def __init__(self, service):
        self.service, self.store, self.db = service, service.store, service.db

    def initialize(self, session_id):
        """Set the initial display name inside the existing creation transaction."""
        self.db.execute("""INSERT INTO research_session_metadata(session_id,title,revision,updated_at)
            VALUES(:session,:session,0,:updated) ON CONFLICT(session_id) DO NOTHING""",
            {"session": session_id, "updated": now()})

    def get(self, session_id):
        result = self.store.one(f"SELECT s.id,{LIST_COLUMNS} FROM research_sessions s {LIST_JOIN} WHERE s.id=:id", {"id": session_id})
        if result is None:
            raise KeyError(session_id)
        result["archived"] = bool(result["archived"])
        return result

    def name_initial(self, session_id, title):
        """Adopt one initial name only before a name or visibility choice is saved."""
        with self.store.transaction(session_id):
            previous = self.get(session_id)
            if previous["metadata_revision"]:
                return previous
            return self.update(session_id, {"title": title}, expected_revision=0)

    def update(self, session_id, changes, *, expected_revision, command_id=None):
        if not isinstance(changes, dict) or not changes or set(changes) - {"title", "archived"}:
            raise ValueError("Session metadata changes contain title and/or archived only")
        if "title" in changes and (not isinstance(changes["title"], str) or not changes["title"].strip()):
            raise ValueError("title must be nonempty text")
        if "archived" in changes and type(changes["archived"]) is not bool:
            raise ValueError("archived must be a boolean")
        if type(expected_revision) is not int or expected_revision < 0:
            raise ValueError("expected_revision must be a nonnegative metadata revision")
        request = dict(session_id=session_id, changes=deepcopy(changes), expected_revision=expected_revision)
        with self.store.transaction(session_id, command_id=command_id):
            saved = self.store.replay(command_id, "session_metadata", request)
            if saved is not None:
                return saved
            previous = self.get(session_id)
            if previous["metadata_revision"] != expected_revision:
                raise Conflict("Session metadata changed; read its current metadata_revision")
            title = changes.get("title", previous["title"])
            archived = changes.get("archived", previous["archived"])
            # Explicitly keeping the displayed name is still a human choice.
            initial_title = "title" in changes and not previous["metadata_revision"]
            if initial_title or (title, archived) != (previous["title"], previous["archived"]):
                stamp = now()
                archived_at = (previous["archived_at"] or stamp) if archived else None
                self.db.execute("""INSERT INTO research_session_metadata(session_id,title,archived_at,revision,updated_at)
                    VALUES(:session,:title,:archived,:revision,:updated)
                    ON CONFLICT(session_id) DO UPDATE SET title=excluded.title,archived_at=excluded.archived_at,
                    revision=excluded.revision,updated_at=excluded.updated_at""",
                    {"session": session_id, "title": title, "archived": archived_at,
                     "revision": expected_revision + 1, "updated": stamp})
                result = self.get(session_id)
                self.store.event(session_id, "session_metadata_changed", result)
            else:
                result = previous
            self.store.remember(command_id, "session_metadata", request, result)
            return result
