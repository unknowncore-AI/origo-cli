"""Explicitly continue an unfinished semantic stage through its existing owner."""
import json

from ..ttcs._runs import Conflict, RunBindings
from ..context.measurement import needs_initial_refresh
from ._storage import encoded, identity, operation_lock
from .task_continuation import append_context, retained_native, retained_preparation


def _shape(kind):
    return (("knowledge_overview_stages", "run_task_id", "knowledge-overview")
            if kind == "overview" else
            ("knowledge_synthesis_stages", "run_id", "knowledge-synthesis"))


def _result(knowledge, kind, run_id):
    if kind == "overview":
        return knowledge.collect(run_id)
    row = knowledge.db.execute("SELECT snapshot FROM auxiliary_runs WHERE run_id=:run", {"run": run_id}).fetchone()
    if row is None or not row["snapshot"]:
        raise KeyError(run_id)
    return {"snapshot": json.loads(row["snapshot"]), "result_ref": None}


def _prepare_stage(tasks, child, child_row, kind, target, command_id, check):
    knowledge, db = tasks.knowledge, tasks.db
    table, run_column, owner_kind = _shape(kind)
    successor = "knowledge-stage-continue:" + identity([child_row["key"], target["stage_id"], command_id, target["run_id"]])
    current = db.execute(f"SELECT {run_column} FROM {table} WHERE task_key=:key AND stage_id=:stage",
                         {"key": child_row["key"], "stage": target["stage_id"]}).fetchone()
    if current and current[0] == successor:
        return successor
    if current is None or current[0] != target["run_id"]:
        raise Conflict("The reading stage has already continued from this source")
    result = _result(knowledge, kind, target["run_id"])
    if result.get("native_created") is False:
        spec, messages, tail_users, context = retained_preparation(knowledge.get_task(target["run_id"]), result["result_ref"])
    else:
        snapshot = result["snapshot"]
        if snapshot["status"] not in {"completed", "cancelled", "failed"}:
            raise Conflict("An active reading stage uses its existing Run controls")
        spec, messages, tail_users, context = retained_native(knowledge, snapshot, result["result_ref"])
    message = {"message_id": successor + ":request", "role": "user", "content": [{"type": "text", "text":
        "Continue this material-reading stage from its retained work and return the requested structured result. "
        "Resolve the reported issue without repeating completed tool actions.\n" +
        encoded({"issue": target["error"].get("message", "The stage did not finish")})}]}
    append_context(spec, messages, tail_users, context, message, successor,
        "Continue the same reading stage. Earlier tool results are retained observations, not actions to replay.\n")
    spec["domain"] = {**spec["domain"], "id": successor}
    initial_refresh = needs_initial_refresh(spec)
    create = successor + ":create"
    check()
    with db.transaction(write=True, owner=(owner_kind, child_row["key"]), owners=(
            ("knowledge-task", successor), ("knowledge-run", successor), ("knowledge-command", create))):
        current = db.execute(f"SELECT {run_column} FROM {table} WHERE task_key=:key AND stage_id=:stage",
                             {"key": child_row["key"], "stage": target["stage_id"]}).fetchone()
        if current[0] != target["run_id"]:
            if current[0] == successor:
                return successor
            raise Conflict("The reading stage changed before continuation was saved")
        if kind == "overview":
            knowledge.prepare_submission(successor, spec, operation_id=create, initial_context_refresh=initial_refresh)
            db.execute("""UPDATE knowledge_overview_stages SET run_task_id=:run,spec_json=:spec,error_json=NULL
                WHERE task_key=:key AND stage_id=:stage""", {"key": child_row["key"], "stage": target["stage_id"],
                    "run": successor, "spec": encoded(spec)})
        else:
            owner = child._owner(child_row["key"], target)
            RunBindings.reserve(db, owner, successor, spec, initial_context_refresh=initial_refresh)
            db.execute("""UPDATE knowledge_synthesis_stages SET run_id=:run,error_json=NULL
                WHERE task_key=:key AND stage_id=:stage""", {"key": child_row["key"], "stage": target["stage_id"],
                    "run": successor})
    return successor


def continue_failed(tasks, row, scope, command_id, check, *, resume_runs=()):
    """Bind a user command once, including after lost replies and later pauses."""
    key = identity([scope, row["operation_id"], "continue_stages", command_id])
    accepted = tasks.db.execute("SELECT request_json,result_json FROM knowledge_user_commands WHERE key=:key", {"key": key}).fetchone()
    if accepted and accepted["result_json"]:
        return True
    kind = row["kind"]
    child = tasks._child(row)
    try:
        child_row = child._row(tasks._child_id(row), scope)
    except KeyError:
        return False
    table, run_column, owner_kind = _shape(kind)
    child_request = json.loads(child_row["request_json"])
    owner_key = child._keys(child_request, scope)[2] if kind == "overview" else child_row["key"]
    with operation_lock(tasks.knowledge.state_path, child.root / (owner_key + ".lock"), owner_kind, owner_key) as child_check:
        if accepted:
            saved = json.loads(accepted["request_json"])
            targets = saved["stages"]
            resume_runs = saved.get("resume_runs", [])
        else:
            if kind == "overview":
                child._recover_completed(child_row, child_check)
            targets = [{"stage_id": item["stage_id"], "run_id": item[run_column], "error": json.loads(item["error_json"])}
                for item in tasks.db.execute(f"""SELECT stage_id,{run_column},error_json FROM {table}
                    WHERE task_key=:key AND output_json IS NULL AND error_json IS NOT NULL AND {run_column} IS NOT NULL
                    ORDER BY level,position""", {"key": child_row["key"]})]
            if not targets:
                return False
            check()
            child_check()
            with tasks.db.transaction(write=True, owner=("knowledge-user-task", row["key"])):
                tasks.db.execute("""INSERT INTO knowledge_user_commands(key,scope_json,operation,request_json)
                    VALUES(:key,:scope,'continue_stages',:request)""", {"key": key, "scope": encoded(scope),
                        "request": encoded({"stages": targets, "resume_runs": list(resume_runs)})})
        runs = [_prepare_stage(tasks, child, child_row, kind, target, command_id, child_check) for target in targets]
        check()
        child_check()
        with tasks.db.transaction(write=True, owner=("knowledge-user-task", row["key"]),
                                  owners=((owner_kind, child_row["key"]),)):
            if kind == "overview":
                child._update(child_row["key"], status="pending")
            else:
                child._update(child_row["key"], "pending", "synthesis")
            tasks._save(row["key"], "pending")
            tasks.db.execute("UPDATE knowledge_user_commands SET result_json=:result WHERE key=:key",
                             {"key": key, "result": encoded({"run_ids": runs})})
            RunBindings.enqueue(tasks.db, "knowledge-user-task:" + row["key"], "continue", "resume",
                                {"run_ids": list(resume_runs)}, command_id)
    return True
