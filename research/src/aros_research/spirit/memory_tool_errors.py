import json
import logging

from ..continuation_errors import category
from ..core.run_identity import same_owner
from ..core.store import encode, now
from ..database import transaction
from ..storage.sql import json_text
from ..support_tool_errors import call_blockers


LOG = logging.getLogger(__name__)
KIND = "spirit_memory_tool_errors"


def _decode(value, run_id):
    try:
        record = json.loads(value) if value else None
    except (TypeError, json.JSONDecodeError):
        return None
    return record if isinstance(record, dict) and record.get("kind") == KIND and record.get("run_id") == run_id else None


def terminal_error(value, run_id, message):
    record = _decode(value, run_id)
    return encode({**record, "terminal_error": message}) if record is not None else message


class SpiritToolFailures:
    def __init__(self, path, run_id, job_id, session_id):
        self.path, self.run_id, self.job_id, self.session_id = path, run_id, job_id, session_id

    @classmethod
    def for_snapshot(cls, path, snapshot):
        spec = snapshot["spec"]
        with transaction(path) as db:
            scope = json_text(db.dialect, "r.control_data", "spec", "scope")
            domain = json_text(db.dialect, "r.control_data", "spec", "domain")
            row = db.execute(f"""SELECT j.id,j.session_id,r.id AS run_id,{scope} AS scope,{domain} AS domain
                FROM research_spirit_memory_jobs j JOIN research_runs r ON r.id=j.run_id
                WHERE r.id=:run AND r.kind='auxiliary' AND r.actor IN ('SessionSpirit','Memory/Spirit')
                  AND r.session_id=j.session_id""", {"run": spec["run_id"]}).fetchone()
            if row is None or row["run_id"] != spec["run_id"] or not same_owner(
                    {"scope": json.loads(row["scope"]), "domain": json.loads(row["domain"])}, spec):
                return None
        return cls(path, row["run_id"], row["id"], row["session_id"])

    def _row(self, db):
        return db.execute("""SELECT state,error FROM research_spirit_memory_jobs
            WHERE id=:job AND run_id=:run AND session_id=:session""",
            {"job": self.job_id, "run": self.run_id, "session": self.session_id}).fetchone()

    def _active(self, db, record):
        if record is None:
            return {}
        completed = db.execute("""SELECT command_id FROM research_outbox WHERE run_id=:run
            AND session_id=:session AND operation='control' AND state='done'""",
            {"run": self.run_id, "session": self.session_id}).fetchall() if record.get("resumes") else ()
        released = {(call_id, sequence) for row in completed
                    for call_id, sequence in record["resumes"].get(row["command_id"], {}).items()}
        return {call_id: value for call_id, value in record.get("tool_errors", {}).items()
                if (call_id, value["sequence"]) not in released}

    def _errors(self, db):
        row = self._row(db)
        return self._active(db, _decode(row["error"], self.run_id)) if row and row["state"] == "running" else {}

    def held_calls(self):
        with transaction(self.path) as db:
            return set(self._errors(db))

    def blockers(self, state, pending_calls):
        if (state.get("run_id") or state.get("spec", {}).get("run_id")) != self.run_id:
            return []
        with transaction(self.path) as db:
            return call_blockers(state, self._errors(db), pending_calls)

    def public_error(self, value, status):
        record = _decode(value, self.run_id)
        if record is None:
            return value
        if record.get("terminal_error"):
            return record["terminal_error"]
        if status == "published":
            return None
        with transaction(self.path) as db:
            errors = self._active(db, record)
        return next(iter(errors.values()))["error"]["message"] if errors else None

    def record(self, state, call, error):
        kind = category(error)
        if kind not in {"internal", "contract"} or (state.get("run_id") or state.get("spec", {}).get("run_id")) != self.run_id:
            return False
        with transaction(self.path, write=True, owner=("session", self.session_id)) as db:
            row = self._row(db)
            if row is None or row["state"] != "running":
                return False
            record = _decode(row["error"], self.run_id)
            if row["error"] and record is None:
                return False
            record = record or {"kind": KIND, "run_id": self.run_id, "sequence": 0, "tool_errors": {}, "resumes": {}}
            call_id = call["tool_call_id"]
            if call_id in self._active(db, record):
                return True
            record["sequence"] += 1
            record["tool_errors"][call_id] = {"sequence": record["sequence"], "error": {
                "code": "support_tool_" + kind + "_error",
                "message": "Research encountered a tool error. The original call is retained; its effects are unconfirmed.",
                "details": {"tool_call_id": call_id, "tool_name": call["name"], "effects": "unconfirmed"}}}
            self._save(db, record)
            db.execute("INSERT INTO research_events(session_id,kind,data,created_at) VALUES(:session,:kind,:data,:now)",
                {"session": self.session_id, "kind": "spirit_memory_tool_failed", "now": now(),
                 "data": encode({"job_id": self.job_id, "run_id": self.run_id, "tool_call_id": call_id})})
        LOG.error("Memory tool %s (%s) failed for Run %s", call_id, call["name"], self.run_id,
                  exc_info=(type(error), error, error.__traceback__))
        return True

    def capture_resume(self, db, command_id):
        row = self._row(db)
        if row is None or row["state"] != "running":
            raise ValueError("The original Memory task is no longer running")
        record = _decode(row["error"], self.run_id)
        if row["error"] and record is None:
            raise ValueError("The Memory task has another unresolved error")
        record = record or {"kind": KIND, "run_id": self.run_id, "sequence": 0, "tool_errors": {}, "resumes": {}}
        if command_id not in record["resumes"]:
            record["resumes"][command_id] = {call_id: value["sequence"] for call_id, value in self._active(db, record).items()}
            self._save(db, record)

    def _save(self, db, record):
        db.execute("UPDATE research_spirit_memory_jobs SET error=:error WHERE id=:job AND run_id=:run",
                   {"error": encode(record), "job": self.job_id, "run": self.run_id})
