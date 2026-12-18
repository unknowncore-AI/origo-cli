"""Original human task corrections, appended without rewriting Run prefixes."""
import json

from aros_research.context.compiler import text_message
from aros_research.client import HarnessError
from aros_research.ttcs._runs import Conflict, NotReady, RunBindings, digest, encode, project_run, transaction


class MemoryBindings(RunBindings):
    def flush(self, owner):
        while True:
            try:
                return super().flush(owner)
            except HarnessError as error:
                if error.status != 409:
                    raise
                with transaction(self.path) as db:
                    pending = db.execute("""SELECT c.*,r.run_id FROM auxiliary_commands c
                        JOIN auxiliary_runs r USING(owner,branch_id) WHERE c.owner=:owner AND c.delivered=0
                        ORDER BY c.ordinal LIMIT 1""", {"owner": owner}).fetchone()
                if pending is None or pending["operation"] != "input":
                    raise
                current = self.gateway.get(pending["run_id"])
                if current["status"] not in {"completed", "failed", "cancelled"}:
                    raise
                # The authored input remains in long_memory_inputs and is inherited
                # by later stages/explicit repairs. A terminal race is not delivery.
                with transaction(self.path, write=True, owner=("auxiliary-run", pending["run_id"])) as db:
                    self._snapshot(db, pending["run_id"], current)
                    db.execute("UPDATE auxiliary_commands SET delivered=1 WHERE command_id=:id",
                               {"id": pending["command_id"]})


def _messages(db, job_id):
    rows = db.execute("SELECT * FROM long_memory_inputs WHERE job_id=:job ORDER BY position", {"job": job_id}).fetchall()
    return [text_message("memory-input:" + digest([job_id, row["command_id"]]), "user", row["message"]) for row in rows]


def pending(memory, job_id, snapshot, *, db):
    from .children import unread_inputs
    return unread_inputs(snapshot, _messages(db, job_id), run_suffix=True)


def submit(memory, job_id, message, command_id, *, source):
    if not isinstance(message, str) or not message.strip() or not isinstance(command_id, str) or not command_id.strip():
        raise ValueError("A nonempty original message and command_id are required")
    owner = "long-memory:" + job_id
    with memory._write_job(job_id) as db:
        previous = db.execute("SELECT * FROM long_memory_inputs WHERE job_id=:job AND command_id=:command",
                              {"job": job_id, "command": command_id}).fetchone()
        if previous:
            if previous["message"] != message or previous["source"] != encode(source):
                raise Conflict("Memory input command already names different text or author")
            receipt = json.loads(previous["receipt"])
        else:
            job = db.execute("SELECT status,outputs FROM long_memory_jobs WHERE job_id=:job", {"job": job_id}).fetchone()
            if job["status"] not in {"running", "ready", "paused", "failed", "invalid_output", "cancelled"}:
                raise NotReady("The Memory task has settled; revise its published memory or start an explicit new task")
            rows = db.execute("SELECT * FROM auxiliary_runs WHERE owner=:owner ORDER BY rowid", {"owner": owner}).fetchall()
            recipients = []
            for row in rows:
                if project_run(row)["status"] not in {"completed", "failed", "cancelled"}:
                    native = text_message("memory-input:" + digest([job_id, command_id]) + ":" + row["run_id"], "user", message)
                    RunBindings.enqueue(db, owner, row["branch_id"], "input", native, command_id)
                    recipients.append(row["run_id"])
            receipt = {"job_id": job_id, "command_id": command_id, "run_ids": recipients, "status": "accepted"}
            position = db.execute("SELECT COALESCE(MAX(position),0)+1 FROM long_memory_inputs WHERE job_id=:job", {"job": job_id}).fetchone()[0]
            db.execute("""INSERT INTO long_memory_inputs(job_id,position,command_id,message,source,receipt)
                VALUES(:job,:position,:command,:message,:source,:receipt)""",
                {"job": job_id, "position": position, "command": command_id, "message": message,
                 "source": encode(source), "receipt": encode(receipt)})
            memory._invalidate_input_outputs(db, job_id, json.loads(job["outputs"]))
    memory.runs.flush(owner)
    return receipt


def append(memory, spec, job_id, *, db=None):
    if db is None:
        with transaction(memory.path) as db:
            saved = _messages(db, job_id)
    else:
        saved = _messages(db, job_id)
    present = {message["message_id"] for message in spec["messages"]}
    for message in saved:
        ident = message["message_id"]
        if not any(value == ident or value.startswith(ident + ":") for value in present):
            message["message_id"] += ":" + spec["run_id"]
            spec["messages"].append(message)
    return spec
