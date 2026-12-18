"""Human controls reuse the saved import/task and its existing command outbox."""
import json

from ..client import HarnessError
from ..ttcs._runs import RunBindings
from ..storage.sql import json_text
from ._storage import encoded, identity, normalize_scope, operation_lock
from .client import UniverseConflict
from .control_state import parent, user_state
from .download import RETRYABLE_TRANSFER_CODES
from .user_tasks import _now


def _owner(group):
    return ("knowledge-acquisition:" if group["kind"] == "acquisition" else "knowledge-user-task:") + group["key"]


def _command(owner, command_id):
    return "aux-" + identity([owner, "control", command_id])


def _accepted(knowledge, group, action, command_id):
    row = knowledge.db.execute("SELECT payload FROM auxiliary_commands WHERE command_id=:id",
                               {"id": _command(_owner(group), command_id)}).fetchone()
    if row is None:
        return False
    saved = json.loads(row["payload"])
    if saved["group"] != group or saved["action"] != action:
        raise UniverseConflict("conflict", "This control command already identifies a different action")
    return True


def _save(knowledge, group, action, command_id, check):
    from .control_runs import targets
    if not isinstance(command_id, str) or not command_id.strip():
        raise ValueError("command_id must be nonempty text")
    if action not in {"pause", "cancel", "resume"}:
        raise ValueError("Knowledge work control requires pause, cancel or resume")
    owner = _owner(group)
    if _accepted(knowledge, group, action, command_id):
        flush(knowledge, owner, check)
        return
    flush(knowledge, owner, check)
    # Resume targets are frozen before releasing the hold. Stop targets are
    # frozen after already-admitted work reaches its existing owner boundary.
    selected = targets(knowledge, group, action) if action == "resume" else None
    state = {"pause": "paused", "cancel": "cancelled", "resume": "active"}[action]
    check()
    with knowledge.db.transaction(write=True, owner=("knowledge-" + group["kind"], group["key"])):
        if group["kind"] == "acquisition":
            knowledge.db.execute("UPDATE knowledge_acquisitions SET control_state=:state WHERE key=:key",
                                  {"state": state, "key": group["key"]})
            if action == "resume":
                _retry_transfers(knowledge, group["key"])
                knowledge.db.execute("""UPDATE knowledge_user_tasks SET status='pending',error_json=NULL,updated_at=:now
                    WHERE parent_acquisition_key=:key AND status IN ('paused','cancelled','failed','partial')""",
                    {"key": group["key"], "now": _now()})
        else:
            knowledge.db.execute("""UPDATE knowledge_user_tasks SET status=:status,updated_at=:now,
                error_json=CASE WHEN :resume THEN NULL ELSE error_json END
                WHERE key=:key AND status<>'ready'""",
                {"key": group["key"], "status": "pending" if state == "active" else state, "now": _now(),
                 "resume": action == "resume"})
        RunBindings.enqueue(knowledge.db, owner, "control", "work_control",
                            {"group": group, "action": action, "targets": selected}, command_id)
    flush(knowledge, owner, check)


def _retry_transfers(knowledge, key):
    db = knowledge.db
    status = json_text(db.dialect, "result_json", "status")
    code = json_text(db.dialect, "result_json", "error", "code")
    codes = {f"code{index}": code for index, code in enumerate(sorted(RETRYABLE_TRANSFER_CODES))}
    parameters = ",".join(":" + name for name in codes)
    rows = db.execute(f"""SELECT ordinal,result_json,progress_json FROM knowledge_acquisition_items
        WHERE task_key=:key AND done=1 AND {status}='download_failed' AND {code} IN ({parameters})""",
        {"key": key, **codes}).fetchall()
    for row in rows:
        result = {**json.loads(row["result_json"]), "status": "retryable_error"}
        progress = json.loads(row["progress_json"])
        progress.pop("transfer_failures", None)
        db.execute("""UPDATE knowledge_acquisition_items SET done=0,interpretation_ready=0,
            result_json=:result,progress_json=:progress
            WHERE task_key=:key AND ordinal=:ordinal""",
            {"key": key, "ordinal": row["ordinal"], "result": encoded(result), "progress": encoded(progress)})
    if rows:
        db.execute("""UPDATE knowledge_acquisitions SET result_json=NULL,files_ready=0,interpretation_ready=0
            WHERE key=:key""", {"key": key})


def flush(knowledge, owner, check):
    from .control_runs import deliver, settle, targets
    rows = knowledge.db.execute("""SELECT command_id,payload FROM auxiliary_commands
        WHERE owner=:owner AND operation='work_control' AND delivered=0 ORDER BY ordinal""", {"owner": owner}).fetchall()
    for row in rows:
        payload = json.loads(row["payload"])
        group, action = payload["group"], payload["action"]
        if payload["targets"] is None:
            settle(knowledge, group)
            payload["targets"] = targets(knowledge, group, action)
            check()
            with knowledge.db.transaction(write=True, owner=("knowledge-" + group["kind"], group["key"])):
                knowledge.db.execute("UPDATE auxiliary_commands SET payload=:payload WHERE command_id=:id",
                                      {"id": row["command_id"], "payload": encoded(payload)})
        pending = False
        for index, target in enumerate(payload["targets"]):
            check()
            try:
                deliver(knowledge, target, group, action, row["command_id"] + ":" + str(index), check)
            except HarnessError as error:
                if target["kind"] != "parser" or error.error.get("code") != "parser_busy":
                    raise
                pending = True
        if pending:
            return
        check()
        with knowledge.db.transaction(write=True, owner=("knowledge-" + group["kind"], group["key"])):
            knowledge.db.execute("UPDATE auxiliary_commands SET delivered=1 WHERE command_id=:id", {"id": row["command_id"]})


def control_acquisition(knowledge, operation_id, action, *, scope, command_id):
    scope = normalize_scope(scope)
    key = identity([scope, operation_id])
    acquirer = knowledge._acquirer()
    acquirer.summary(operation_id, scope=scope)
    with acquirer._lock("control", key) as check:
        _save(knowledge, {"kind": "acquisition", "key": key}, action, command_id, check)
    return acquirer.summary(operation_id, scope=scope)


def flush_acquisition(knowledge, operation_id, scope):
    key = identity([normalize_scope(scope), operation_id])
    owner = _owner({"kind": "acquisition", "key": key})
    if not knowledge.db.execute("""SELECT 1 FROM auxiliary_commands WHERE owner=:owner
            AND operation='work_control' AND delivered=0 LIMIT 1""", {"owner": owner}).fetchone():
        return
    with knowledge._acquirer()._lock("control", key) as check:
        flush(knowledge, owner, check)


def control_user(tasks, operation_id, action, *, scope, command_id):
    row = tasks._row(operation_id, scope)
    imported = parent(tasks.knowledge, row)
    if imported is not None:
        control_acquisition(tasks.knowledge, imported[0], action, scope=imported[1], command_id=command_id)
    else:
        key = row["key"]
        with operation_lock(tasks.knowledge.state_path, tasks.root / (key + ".lock"), "knowledge-user-task", key) as check:
            tasks._flush_controls(key, check)
            _save(tasks.knowledge, {"kind": "user-task", "key": key}, action, command_id, check)
    return tasks.get(operation_id, scope=scope)


def _continued(tasks, row, command_id):
    operation = "continue_organization" if row["kind"] == "organize" else "continue_stages"
    key = identity([json.loads(row["scope_json"]), row["operation_id"], operation, command_id])
    if tasks.db.execute("SELECT 1 FROM knowledge_user_commands WHERE key=:key", {"key": key}).fetchone():
        return True
    if row["kind"] == "organize":
        event = tasks.knowledge.tasks()._command_event(tasks._child_id(row), command_id)
        return bool(event and event["kind"] in {"resume_requested", "continuation_requested"})
    owner = _owner({"kind": "user-task", "key": row["key"]})
    command = "aux-" + identity([owner, "continue", command_id])
    return tasks.db.execute("SELECT 1 FROM auxiliary_commands WHERE command_id=:id", {"id": command}).fetchone() is not None


def resume_user(tasks, operation_id, *, scope, command_id):
    row = tasks._row(operation_id, scope)
    key = row["parent_acquisition_key"]
    group = {"kind": "acquisition", "key": key} if key is not None else {"kind": "user-task", "key": row["key"]}
    if not _accepted(tasks.knowledge, group, "resume", command_id):
        if user_state(tasks.knowledge, row) == "active":
            return None
        # An earlier continuation cannot become a new release of a later hold.
        if _continued(tasks, row, command_id):
            return tasks.get(operation_id, scope=scope)
    control_user(tasks, operation_id, "resume", scope=scope, command_id=command_id)
    return tasks.resume(operation_id, scope=scope)
