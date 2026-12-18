"""Incremental human/Main dialogue and published Mind capture, without model work."""
from dataclasses import asdict
import json

from .core.store import encode, identity, now
from .database import migrate
from .storage.sql import json_text
from .views import decode


SCHEMA = "research-dialogue-capture.v1"


def _initialize(service):
    migrate(service.db, "research_0019")


def pending_dialogue_sessions(service, *, limit=100):
    """Bounded indexed discovery; no message bodies, source reads or model calls."""
    if type(limit) is not int or not 1 <= limit <= 1000:
        raise ValueError("Dialogue discovery limit must be 1..1000")
    _initialize(service)
    return [row[0] for row in service.db.execute("""SELECT s.id FROM research_sessions s
        LEFT JOIN research_dialogue_cursors c ON c.session_id=s.id
        WHERE EXISTS(SELECT 1 FROM research_dialogue_captures p WHERE p.session_id=s.id AND p.source_cut IS NULL)
        OR EXISTS(SELECT 1 FROM research_messages m WHERE m.session_id=s.id AND m.seq>COALESCE(c.message_seq,0))
        OR EXISTS(SELECT 1 FROM research_spirit_memory m WHERE m.session_id=s.id AND m.revision>COALESCE(c.mind_revision,0))
        ORDER BY COALESCE(c.event_seq,0),s.id LIMIT :limit""", {"limit": limit})]


def _events(service, session_id, messages, minds):
    references = {"message_id": {row["id"] for row in messages},
                  "run_id": {row["source_run_id"] for row in messages if row.get("source_run_id")}
                            | {row["run_id"] for row in minds}}
    found = {}
    for field, ids in references.items():
        if not ids:
            continue
        values = {"session": session_id, **{f"id{index}": ident for index, ident in enumerate(sorted(ids))}}
        parameters = ",".join(":" + key for key in values if key != "session")
        source = json_text(service.db.dialect, "data", field)
        for row in service.store.all(f"SELECT * FROM research_events WHERE session_id=:session AND {source} IN ({parameters})", values):
            found[row["seq"]] = decode(row, "data")
    return [found[key] for key in sorted(found)]


def _freeze(service, session_id, limit):
    from .purge import session_selected
    # Read one coherent source snapshot without reserving the shared writer.
    with service.db.transaction():
        if session_selected(service, session_id):
            return None
        session = decode(service.store.require("research_sessions", session_id), "scope")
        pending = service.store.one("""SELECT c.*,p.payload FROM research_dialogue_captures c
            JOIN research_dialogue_payloads p ON p.id=c.id
            WHERE c.session_id=:session AND c.source_cut IS NULL""", {"session": session_id})
        if pending:
            return pending
        cursor = service.store.one("SELECT * FROM research_dialogue_cursors WHERE session_id=:session", {"session": session_id})
        after_message, after_mind = (cursor["message_seq"], cursor["mind_revision"]) if cursor else (0, 0)
        messages = [decode(row, "content") for row in service.store.all("""SELECT * FROM research_messages
            WHERE session_id=:session AND seq>:after ORDER BY seq LIMIT :limit""",
            {"session": session_id, "after": after_message, "limit": limit})]
        minds = [decode(row, "content", "artifacts", "source_cut") for row in service.store.all("""SELECT * FROM research_spirit_memory
            WHERE session_id=:session AND revision>:after ORDER BY revision LIMIT :limit""",
            {"session": session_id, "after": after_mind, "limit": limit})]
        if not messages and not minds:
            return None
        through_message = messages[-1]["seq"] if messages else after_message
        through_mind = minds[-1]["revision"] if minds else after_mind
        ranges = {"messages": {"after_seq": after_message, "through_seq": through_message},
                  "minds": {"after_revision": after_mind, "through_revision": through_mind}}
        captured_at, capture_id = now(), identity("dialogue")
        events = _events(service, session_id, messages, minds)
        goal = service.store.one("SELECT * FROM research_goals WHERE session_id=:session AND revision=:revision",
                                {"session": session_id, "revision": session["goal_revision"]})
        record = {"schema": SCHEMA, "identity": {"scope": session["scope"], "session_id": session_id, "capture_id": capture_id},
                  "session": {"original_goal": session["original_goal"], "current_goal": goal},
                  "ranges": ranges, "messages": messages, "minds": minds, "events": events,
                  "capture": {"event_cursor_kind": "dialogue_capture_frozen",
                              "created_at": captured_at, "event_coverage": [row["seq"] for row in events]}}
    values = {"id": capture_id, "session_id": session_id, "after_message": after_message,
              "through_message": through_message, "after_mind": after_mind, "through_mind": through_mind,
              "payload": encode(record), "created_at": captured_at}
    with service.store.transaction(session_id):
        if session_selected(service, session_id):
            return None
        pending = service.store.one("""SELECT id FROM research_dialogue_captures
            WHERE session_id=:session AND source_cut IS NULL""", {"session": session_id})
        if not pending:
            cursor = service.store.one("SELECT message_seq,mind_revision FROM research_dialogue_cursors WHERE session_id=:session",
                                       {"session": session_id})
            current = (cursor["message_seq"], cursor["mind_revision"]) if cursor else (0, 0)
            if current != (after_message, after_mind):
                return None
            # Appends leave this prefix valid; a new capture must use its current owner.
            owner = service.store.one("SELECT scope FROM research_sessions WHERE id=:session", {"session": session_id})
            if json.loads(owner["scope"]) != session["scope"]:
                return None
            event = service.db.execute("""INSERT INTO research_events(session_id,kind,data,created_at)
                VALUES(:session,'dialogue_capture_frozen',:data,:created) RETURNING seq""",
                {"session": session_id, "data": encode({"capture_id": capture_id, "ranges": ranges}),
                 "created": captured_at}).fetchone()[0]
            values["through_event"] = event
            service.db.execute("""INSERT INTO research_dialogue_captures
                (id,session_id,after_message,through_message,after_mind,through_mind,through_event,created_at)
                VALUES(:id,:session_id,:after_message,:through_message,:after_mind,:through_mind,:through_event,:created_at)""", values)
            service.db.execute("INSERT INTO research_dialogue_payloads(id,payload) VALUES(:id,:payload)",
                               {"id": capture_id, "payload": values["payload"]})
    if pending:
        return service.store.one("""SELECT c.*,p.payload FROM research_dialogue_captures c
            JOIN research_dialogue_payloads p ON p.id=c.id WHERE c.id=:id""", {"id": pending["id"]})
    return {**values, "source_cut": None}


def _record(row):
    record = json.loads(row["payload"])
    # The transaction assigns the event after body preparation. Its stored
    # column is authoritative; old payloads already contain the same value.
    record["capture"]["session_event_seq"] = row["through_event"]
    return record


def publish_dialogue(service, session_id, memory, *, limit=128):
    """Freeze one bounded batch, publish outside SQL, then commit its exact cursor.

    A lost receipt reuses the saved payload and Universe command. New messages
    arriving during publication remain behind neither this batch nor its cut.
    This capture cursor is not Dreaming's learning/publication cursor.
    """
    from .purge import session_selected
    if type(limit) is not int or not 1 <= limit <= 256:
        raise ValueError("Dialogue capture batch size must be 1..256 records per stream")
    _initialize(service)
    row = _freeze(service, session_id, limit)
    if row is None:
        return None
    record = _record(row)
    cut = asdict(memory.capture_dialogue(record))
    with service.store.transaction(session_id):
        if session_selected(service, session_id):
            return None
        saved = service.store.one("SELECT source_cut FROM research_dialogue_captures WHERE id=:id", {"id": row["id"]})
        if saved["source_cut"] is None:
            service.db.execute("""UPDATE research_dialogue_captures SET source_cut=:cut,published_at=:published
                WHERE id=:id""", {"id": row["id"], "cut": encode(cut), "published": now()})
            service.db.execute("""INSERT INTO research_dialogue_cursors(session_id,message_seq,mind_revision,event_seq)
                VALUES(:session,:message,:mind,:event) ON CONFLICT(session_id) DO UPDATE SET
                message_seq=excluded.message_seq,mind_revision=excluded.mind_revision,event_seq=excluded.event_seq""",
                {"session": session_id, "message": row["through_message"], "mind": row["through_mind"], "event": row["through_event"]})
        elif json.loads(saved["source_cut"]) != cut:
            raise ValueError("Frozen dialogue capture already has another publication receipt")
    return {"capture_id": row["id"], "source_cut": cut,
            "ranges": record["ranges"]}
