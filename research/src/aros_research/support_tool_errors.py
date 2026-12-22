from copy import deepcopy
import json
import logging
from pathlib import Path

from .continuation_errors import category
from .core.run_identity import same_owner
from .database import transaction
from .loop_compat import metadata
from .storage.sql import json_text
from .support_parent import SPIRIT_MEMORY_ACTORS
from .ttcs._runs import RunBindings


LOG = logging.getLogger(__name__)
TTCS_ACTORS = frozenset({"TTCS/Generator", "TTCS/Verifier", "TTCS/Reviewer", "TTCS/Integrator"})


def _saved(db, run_id):
    row = db.execute("SELECT observations FROM auxiliary_runs WHERE run_id=:run", {"run": run_id}).fetchone()
    return json.loads(row["observations"]) if row is not None else None


def _errors(db, run_id):
    field = json_text(db.dialect, "control_data", "observations", "tool_errors")
    row = db.execute(f"SELECT {field} AS errors FROM auxiliary_runs WHERE run_id=:run", {"run": run_id}).fetchone()
    if row is None:
        return {}
    if row["errors"] is not None:
        return json.loads(row["errors"])
    saved = _saved(db, run_id)
    return saved.get("tool_errors", {}) if saved is not None else {}


def _run_id(state):
    return state.get("run_id") or state.get("spec", {}).get("run_id")


def call_blockers(state, errors, pending_calls):
    if state.get("status") != "waiting" or state.get("waiting_reason") != "external_tools":
        return []
    pending = {call["tool_call_id"] for call in pending_calls}
    return [{"run_id": _run_id(state), "waiting_reason": state["waiting_reason"],
             "error": deepcopy(value["error"])}
            for call_id, value in errors.items() if call_id in pending]


def _adopt_legacy(db, run_id, task_id=None):
    present = (db.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name='knowledge_tasks'").fetchone()
               if db.dialect == "sqlite" else db.execute("SELECT to_regclass('knowledge_tasks')").fetchone()[0])
    if not present:
        return None
    task = db.execute("SELECT task_id,spec_json FROM knowledge_tasks WHERE run_id=:run", {"run": run_id}).fetchone()
    if task is None or task_id is not None and task["task_id"] != task_id:
        return None
    from .knowledge.tasks import KnowledgeTasks
    RunBindings.attach(db, KnowledgeTasks._owner(task["task_id"]), task["task_id"],
                       metadata(json.loads(task["spec_json"])))
    return _saved(db, run_id)


class ToolFailures:
    def __init__(self, path, run_id, *, legacy_task_id=None):
        self.path, self.run_id = path, run_id
        self.legacy_task_id = legacy_task_id

    def held_calls(self):
        with transaction(self.path) as db:
            return set(_errors(db, self.run_id))

    def record(self, state, call, error):
        kind = category(error)
        if kind not in {"internal", "contract"} or _run_id(state) != self.run_id:
            return False
        call_id = call["tool_call_id"]
        with transaction(self.path, write=True, owner=("auxiliary-run", self.run_id)) as db:
            observations = _saved(db, self.run_id)
            if observations is None and self.legacy_task_id is not None:
                observations = _adopt_legacy(db, self.run_id, self.legacy_task_id)
            if observations is None:
                return False
            errors = observations.setdefault("tool_errors", {})
            if call_id in errors:
                return True
            sequence = observations.get("_tool_error_sequence", 0) + 1
            observations["_tool_error_sequence"] = sequence
            errors[call_id] = {"sequence": sequence, "error": {
                "code": "support_tool_" + kind + "_error",
                "message": "Research encountered a tool error. The original call is retained; its effects are unconfirmed.",
                "details": {"tool_call_id": call_id, "tool_name": call["name"], "effects": "unconfirmed"}}}
            RunBindings._observations(db, self.run_id, observations)
        LOG.error("Auxiliary tool %s (%s) failed for Run %s", call_id, call["name"], self.run_id,
                  exc_info=(type(error), error, error.__traceback__))
        return True

    def blockers(self, state, pending_calls):
        if (_run_id(state) != self.run_id or state.get("status") != "waiting"
                or state.get("waiting_reason") != "external_tools"):
            return []
        if not pending_calls:
            return []
        with transaction(self.path) as db:
            errors = _errors(db, self.run_id)
        return call_blockers(state, errors, pending_calls)


def prepare_resume(path, run_id, command_id):
    with transaction(path, write=True, owner=("auxiliary-run", run_id)) as db:
        observations = _saved(db, run_id)
        if observations is None:
            observations = _adopt_legacy(db, run_id)
        if observations is None:
            return
        receipts = observations.setdefault("_tool_error_resumes", {})
        if command_id in receipts:
            return
        receipts[command_id] = {"captured": {call_id: value["sequence"]
            for call_id, value in observations.get("tool_errors", {}).items()}, "completed": False}
        RunBindings._observations(db, run_id, observations)


def complete_resume(path, run_id, command_id):
    with transaction(path, write=True, owner=("auxiliary-run", run_id)) as db:
        observations = _saved(db, run_id)
        if observations is None:
            return
        receipt = observations.get("_tool_error_resumes", {}).get(command_id)
        if receipt is None or receipt["completed"]:
            return
        errors = observations.get("tool_errors", {})
        for call_id, sequence in receipt["captured"].items():
            if errors.get(call_id, {}).get("sequence") == sequence:
                del errors[call_id]
        receipt["completed"] = True
        RunBindings._observations(db, run_id, observations)


def tool_failures(data_dir, storage, snapshot, actor):
    if actor in SPIRIT_MEMORY_ACTORS and snapshot["spec"]["domain"]["kind"] == "research_task":
        from .spirit.memory_tool_errors import SpiritToolFailures
        path = storage.target(Path(data_dir) / "research.sqlite", "research")
        if storage.kind == "sqlite" and not path.local_path.exists():
            return None
        return SpiritToolFailures.for_snapshot(path, snapshot)
    kind = {"Knowledge": "knowledge", "Knowledge/Vision": "knowledge",
            "Memory/Navigator": "long_memory", "Dreaming": "dreaming"}.get(actor,
                "ttcs" if actor in TTCS_ACTORS else None)
    if kind is None:
        return None
    path = storage.target(Path(data_dir) / (kind + ".sqlite"), kind)
    if storage.kind == "sqlite" and not path.local_path.exists():
        return None
    spec = snapshot["spec"]
    run_id = spec["run_id"]
    with transaction(path) as db:
        scope = json_text(db.dialect, "control_data", "spec", "scope")
        domain = json_text(db.dialect, "control_data", "spec", "domain")
        row = db.execute(f"SELECT run_id,{scope} AS scope,{domain} AS domain FROM auxiliary_runs WHERE run_id=:run",
                         {"run": run_id}).fetchone()
        legacy_task_id = None
        if row is None and kind == "knowledge":
            scope = json_text(db.dialect, "spec_json", "scope")
            domain = json_text(db.dialect, "spec_json", "domain")
            row = db.execute(f"SELECT run_id,task_id,{scope} AS scope,{domain} AS domain FROM knowledge_tasks WHERE run_id=:run",
                             {"run": run_id}).fetchone()
            if row is not None:
                legacy_task_id = row["task_id"]
        if row is None:
            return None
        original = {"run_id": row["run_id"], "scope": json.loads(row["scope"]), "domain": json.loads(row["domain"])}
        if original["run_id"] != run_id or not same_owner(original, spec):
            return None
    return ToolFailures(path, run_id, legacy_task_id=legacy_task_id)
