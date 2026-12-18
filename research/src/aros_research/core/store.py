"""Research-owned records and owner transactions; Harness I/O stays outside SQL."""
from __future__ import annotations

from contextlib import contextmanager
from datetime import datetime, timezone
import json
import uuid

from aros_research.database import Connection, migrate
from aros_research.storage.heads import HEADS


def encode(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))


def now():
    return datetime.now(timezone.utc).isoformat()


def identity(prefix):
    return f"{prefix}_{uuid.uuid4().hex}"


def validate_session_id(value):
    if not isinstance(value, str) or not value.strip() or value in {".", ".."} or any(char in value for char in ("/", "\\", "\x00")):
        raise ValueError("A new Session id must be one nonempty path segment")
    return value


class ResearchStore:
    def __init__(self, database: Connection):
        self.db = database
        migrate(self.db, HEADS["research"])

    @contextmanager
    def transaction(self, session_id=None, *, owner=None, owners=(), command_id=None):
        keys = list(owners)
        if session_id is not None:
            keys.append(("session", session_id))
        if owner is not None:
            keys.append(owner)
        if command_id:
            keys.append(("command", command_id))
        with self.db.transaction(write=True, owners=keys):
            yield

    def one(self, sql, parameters=None):
        row = self.db.execute(sql, parameters).fetchone()
        return dict(row) if row is not None else None

    def all(self, sql, parameters=None):
        return [dict(row) for row in self.db.execute(sql, parameters).fetchall()]

    def require(self, table, identifier):
        row = self.one(f"SELECT * FROM {table} WHERE id=:id", {"id": identifier})
        if row is None:
            raise KeyError(identifier)
        return row

    def save_run_context(self, run_id, checkpoint, *, serialized=None):
        from aros_research.run_projection import checkpoint_projection
        self.db.execute("""INSERT INTO research_run_contexts(run_id,checkpoint,trace_checkpoint)
            VALUES(:run,:checkpoint,:trace)""",
            {"run": run_id, "checkpoint": serialized if serialized is not None else encode(checkpoint),
             "trace": encode(checkpoint_projection(checkpoint))})

    def copy_run_context(self, run_id, source_run_id):
        self.db.execute("""INSERT INTO research_run_contexts(run_id,checkpoint,trace_checkpoint)
            SELECT :run,checkpoint,trace_checkpoint FROM research_run_contexts WHERE run_id=:source""",
            {"run": run_id, "source": source_run_id})

    def event(self, session_id, kind, data):
        self.db.execute("""INSERT INTO research_events(session_id,kind,data,created_at)
            VALUES(:session,:kind,:data,:created)""",
            {"session": session_id, "kind": kind, "data": encode(data), "created": now()})

    def event_cursor(self, session_id):
        return self.db.execute("SELECT COALESCE(MAX(seq),0) FROM research_events WHERE session_id=:session",
                               {"session": session_id}).fetchone()[0]

    def replay(self, command_id, operation, request):
        if not command_id:
            return None
        row = self.one("SELECT * FROM research_commands WHERE id=:id", {"id": command_id})
        if row is None:
            return None
        from aros_research.loop_compat import command_request, metadata, OPERATIONS
        saved_operation = OPERATIONS.get(row["operation"], row["operation"])
        if (saved_operation != operation or
                encode(command_request(operation, json.loads(row["request"]))) != encode(command_request(operation, request))):
            raise ValueError("Command identity was already used for a different operation")
        return metadata(json.loads(row["result"]))

    def remember(self, command_id, operation, request, result):
        if command_id:
            self.db.execute("""INSERT INTO research_commands(id,operation,request,result)
                VALUES(:id,:operation,:request,:result) ON CONFLICT(id) DO NOTHING""",
                {"id": command_id, "operation": operation, "request": encode(request), "result": encode(result)})
            if self.replay(command_id, operation, request) != result:
                raise ValueError("Command identity already has a different result")

    def enqueue(self, session_id, run_id, operation, payload, command_id):
        self.db.execute("""INSERT INTO research_outbox
            (command_id,session_id,run_id,operation,payload,created_at)
            VALUES(:command,:session,:run,:operation,:payload,:created)""",
            {"command": command_id, "session": session_id, "run": run_id, "operation": operation,
             "payload": encode(payload), "created": now()})

    def message(self, session_id, actor, content, *, recipient=None, kind="communication", step_id=None,
                source_run_id=None, source_message_id=None, source_tool_call_id=None, sources=None,
                conversation_anchor=None):
        from aros_research.human_identity import current_user_id
        ident = identity("message")
        self.db.execute("""INSERT INTO research_messages
            (id,session_id,actor,recipient,kind,content,step_id,created_at,source_run_id,source_message_id,source_tool_call_id,human_user_id,conversation_anchor)
            VALUES(:id,:session,:actor,:recipient,:kind,:content,:step,:created,:source_run,:source_message,:source_tool,:human,:anchor)""",
            {"id": ident, "session": session_id, "actor": actor, "recipient": recipient, "kind": kind,
             "content": encode(content), "step": step_id, "created": now(),
             "source_run": source_run_id, "source_message": source_message_id,
             "source_tool": source_tool_call_id,
             "human": current_user_id() if actor == "human" else None,
             "anchor": encode(conversation_anchor) if conversation_anchor is not None else None})
        if sources:
            self.db.execute("UPDATE research_messages SET sources=:sources WHERE id=:id",
                            {"id": ident, "sources": encode(sources)})
        self.event(session_id, "message", {"message_id": ident, "actor": actor, "kind": kind})
        return ident
