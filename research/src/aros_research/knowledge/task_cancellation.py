"""Cancel reserved Knowledge work without manufacturing a native Run outcome."""
import json

from ..client import HarnessError
from ..ttcs._runs import RunBindings
from ._storage import encoded, identity


def saved(knowledge, native_task_id):
    row = knowledge.db.execute("""SELECT cancellation_json FROM knowledge_tasks WHERE task_id=:task""",
        {"task": native_task_id}).fetchone()
    return json.loads(row[0]) if row and row[0] else None


def pending(knowledge, native_task_id):
    from .tasks import KnowledgeTasks
    return knowledge.db.execute("""SELECT command_id FROM auxiliary_commands
        WHERE owner=:owner AND branch_id=:branch AND operation='cancel' AND delivered=0
        ORDER BY ordinal LIMIT 1""",
        {"owner": KnowledgeTasks._owner(native_task_id), "branch": native_task_id}).fetchone()


def reconcile(tasks, task_id, row, check):
    """Caller owns the submission lock, never a SQL writer during Host I/O."""
    from .tasks import now
    native = row["current_task_id"]
    command = pending(tasks.knowledge, native)
    if command is None:
        return False
    task = tasks.knowledge.get_task(native)
    if task["acknowledged"]:
        return False
    if tasks.knowledge.gateway is None:
        raise RuntimeError("Reconcile the planned Run before cancelling unacknowledged work")
    try:
        snapshot = tasks.knowledge.gateway.get(task["run_id"])
    except (KeyError, HarnessError) as error:
        if isinstance(error, HarnessError) and error.status != 404:
            raise
    else:
        observed = snapshot["spec"]
        if any(observed[field] != task["spec"][field] for field in ("run_id", "scope", "domain")):
            raise ValueError("Cancellation observed a different native task owner")
        check()
        with tasks.db.transaction(write=True, owner=("knowledge-task", task_id)):
            # A lost create reply is not evidence that no native work exists.
            tasks.db.execute("UPDATE knowledge_tasks SET acknowledged=1 WHERE task_id=:task", {"task": native})
            RunBindings._snapshot(tasks.db, task["run_id"], snapshot)
        return False
    check()
    with tasks.db.transaction(write=True, owner=("knowledge-task", task_id)):
        current = tasks._row(task_id, task["spec"]["scope"], task["spec"]["domain"].get("session_id"))
        if current["current_task_id"] != native or current["result_json"]:
            return True
        result = {"task_id": task_id, "run_id": None, "planned_run_id": task["run_id"],
                  "status": "cancelled", "native_created": False,
                  "receipt_id": identity([task_id, "result", native]),
                  "cancellation_reason": "cancelled_before_create", "cancel_command_id": command["command_id"],
                  "result_ref": None, "result": None, "waiting_reason": None,
                  "pending_input_count": tasks._pending_input_count(native)}
        tasks.db.execute("UPDATE knowledge_tasks SET cancellation_json=:result WHERE task_id=:task",
                         {"task": native, "result": encoded(result)})
        tasks.db.execute("UPDATE knowledge_agent_tasks SET result_json=:result,updated_at=:now WHERE task_id=:task",
                         {"task": task_id, "result": encoded(result), "now": now()})
    # Retain unsent commands and human inputs; do not forge delivery receipts.
    return True
