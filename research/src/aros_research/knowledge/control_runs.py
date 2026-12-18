"""Deliver human controls to the Runs actually bound to a Knowledge task."""
import json

from ..client import HarnessError
from ..storage.sql import json_text
from ._storage import operation_lock
from .control_state import user_matches

TERMINAL = {"completed", "cancelled", "failed"}


def _users(group, alias="u"):
    return f"{alias}.parent_acquisition_key=:group" if group["kind"] == "acquisition" else f"{alias}.key=:group"


def _reading_owner(dialect, kind, group, alias="t"):
    owned = f"EXISTS(SELECT 1 FROM knowledge_user_tasks u WHERE {_users(group)} AND {user_matches(dialect, alias)})"
    if kind == "overview" and group["kind"] == "acquisition":
        owned = f"(COALESCE({alias}.parent_acquisition_key=:group,FALSE) OR {owned})"
    return owned


def targets(knowledge, group, action):
    db, values = knowledge.db, {"group": group["key"]}
    selected = []
    if group["kind"] == "acquisition" and action == "resume":
        status = json_text(db.dialect, "result_json", "status")
        code = json_text(db.dialect, "result_json", "parsing", "error", "code")
        execution = json_text(db.dialect, "progress_json", "parser_execution", "execution_id")
        rows = db.execute(f"""SELECT ordinal,{execution} AS execution_id FROM knowledge_acquisition_items
            WHERE task_key=:group AND done=1 AND {status}='parse_failed'
              AND {code} IN ('parser_process','parser_timeout') AND {execution} IS NOT NULL ORDER BY ordinal""", values)
        selected.extend({"kind": "parser", **dict(row)} for row in rows)
    for kind, table, stages, run in (
            ("overview", "knowledge_overviews", "knowledge_overview_stages", "run_task_id"),
            ("synthesis", "knowledge_syntheses", "knowledge_synthesis_stages", "run_id")):
        rows = db.execute(f"""SELECT t.key,s.stage_id,s.{run} AS run_id FROM {table} t
            JOIN {stages} s ON s.task_key=t.key WHERE {_reading_owner(db.dialect, kind, group)}
              AND s.{run} IS NOT NULL AND s.output_json IS NULL ORDER BY t.key,s.level,s.position""", values)
        selected.extend({"kind": kind, **dict(row)} for row in rows)
    from .organization_views import current_child
    for item in db.execute(f"SELECT * FROM knowledge_user_tasks u WHERE {_users(group)} AND u.kind='organize'", values):
        row = dict(item)
        task_id = knowledge.user_tasks()._child_id(row)
        if not knowledge.tasks().has(task_id, scope=json.loads(row["scope_json"]), session_id=None):
            task_id = current_child(knowledge.user_tasks(), row, incomplete_first=action == "resume")
        if task_id is None:
            continue
        child = knowledge.tasks().get(task_id, scope=json.loads(row["scope_json"]))
        selected.append({"kind": "task", "task_id": task_id, "scope": json.loads(row["scope_json"]),
            "run_id": child.get("run_id") or child.get("planned_run_id"),
            "continue_completed": action == "resume" and row["status"] == "partial"})
    return selected


def _shared(knowledge, target, group):
    if target["kind"] != "overview":
        return False
    row = knowledge.db.execute(f"""SELECT 1 FROM knowledge_overview_stages s
        JOIN knowledge_overviews t ON t.key=s.task_key
        WHERE s.run_task_id=:run AND s.output_json IS NULL AND s.error_json IS NULL
          AND NOT {_reading_owner(knowledge.db.dialect, 'overview', group)} LIMIT 1""",
        {"run": target["run_id"], "group": group["key"]}).fetchone()
    return row is not None


def _native_state(knowledge, run_id):
    try:
        return knowledge.gateway.state(run_id)
    except HarnessError as error:
        if error.status != 404:
            raise
        # The stage can be durably bound before its create is acknowledged.
        # Its owner stays held; there is no native execution to interrupt yet.
        return None


def _reading(knowledge, target, group, action, command_id, check):
    kind = target["kind"]
    child = knowledge._overviews() if kind == "overview" else knowledge._syntheses()
    table, stages, column = (("knowledge_overviews", "knowledge_overview_stages", "run_task_id")
        if kind == "overview" else ("knowledge_syntheses", "knowledge_synthesis_stages", "run_id"))
    saved = knowledge.db.execute(f"SELECT * FROM {table} WHERE key=:key", {"key": target["key"]}).fetchone()
    row, request = dict(saved), json.loads(saved["request_json"])
    scope = json.loads(row["scope_json"])
    lock_key = child._keys(request, scope)[2] if kind == "overview" else row["key"]
    with operation_lock(knowledge.state_path, child.root / (lock_key + ".lock"), "knowledge-" + kind, lock_key) as owned:
        stage = knowledge.db.execute(f"SELECT * FROM {stages} WHERE task_key=:key AND stage_id=:stage",
                                      {"key": row["key"], "stage": target["stage_id"]}).fetchone()
        if stage is None or stage[column] != target["run_id"] or stage["output_json"] is not None:
            return
        if _shared(knowledge, target, group):
            return
        state = _native_state(knowledge, target["run_id"])
        check()
        owned()
        if state is None:
            if kind != "overview" or action != "resume":
                return
            from .task_receipts import saved
            state = saved(knowledge, target["run_id"])
            if state is None:
                return
        if state["status"] not in TERMINAL:
            native_command = command_id + ":" + target["run_id"]
            if action == "resume":
                from ..support_tool_errors import prepare_resume
                prepare_resume(knowledge.state_path, target["run_id"], native_command)
                check()
                owned()
            knowledge.gateway.control(target["run_id"], action, native_command)
            if action == "resume":
                from ..support_tool_errors import complete_resume
                check()
                owned()
                complete_resume(knowledge.state_path, target["run_id"], native_command)
        elif action == "resume" and state["status"] in {"failed", "cancelled"}:
            from .stage_continuation import _prepare_stage
            # Collect the original outcome before continuing; no new stage or
            # model call is needed to recover its saved native context.
            if kind == "overview" and state.get("native_created") is not False:
                child._advance(row["key"], request, json.loads(row["manifest_json"]), dict(stage), owned)
            elif kind != "overview":
                child._advance(row, request, json.loads(row["manifest_json"]), dict(stage), owned)
            failed = {"stage_id": stage["stage_id"], "run_id": target["run_id"],
                      "error": {"message": "Continue the interrupted material reading"}}
            _prepare_stage(knowledge.user_tasks(), child, row, kind, failed, command_id, owned)
            if kind == "overview":
                child._update(row["key"], status="pending")
            else:
                child._update(row["key"], "pending", "synthesis")


def _task(knowledge, target, action, command_id):
    tasks = knowledge.tasks()
    task_id, scope = target["task_id"], target["scope"]
    current = tasks.get(task_id, scope=scope)
    run_id = current.get("run_id") or current.get("planned_run_id")
    if run_id != target["run_id"]:
        return
    if action == "resume" and current["status"] not in TERMINAL:
        tasks.advance(task_id, scope=scope)
        current = tasks.get(task_id, scope=scope)
    if current["status"] in TERMINAL or current.get("result_ref"):
        if action != "resume" or current["status"] == "completed" and not target["continue_completed"]:
            return
        tasks.advance(task_id, scope=scope)
        message = {"message_id": command_id + ":request", "role": "user", "content": [{"type": "text", "text":
            "Continue the original material organization from the retained work. "
            "Reuse saved readings and documents, complete the remaining contribution, and return its references."}]}
        tasks.continue_task(task_id, message, scope=scope, source_run_id=run_id, command_id=command_id)
    else:
        tasks.control(task_id, action, scope=scope, command_id=command_id)
    if action == "resume":
        with knowledge.db.transaction(write=True, owner=("knowledge-task", task_id)):
            knowledge.db.execute("UPDATE knowledge_organization_items SET contribution_json=NULL WHERE child_task_id=:task",
                                  {"task": task_id})
    tasks.dispatch(task_id, scope=scope)


def deliver(knowledge, target, group, action, command_id, check):
    if target["kind"] == "parser":
        knowledge._acquirer().resume_parser_item(group["key"], target["ordinal"],
            target["execution_id"], command_id=command_id, check_control=check)
    elif target["kind"] == "task":
        _task(knowledge, target, action, command_id)
    else:
        _reading(knowledge, target, group, action, command_id, check)


def settle(knowledge, group):
    """Wait for already admitted reader work before accepting the stop boundary."""
    if group["kind"] == "acquisition":
        tasks = knowledge.user_tasks()
        for row in knowledge.db.execute("""SELECT key FROM knowledge_user_tasks
                WHERE parent_acquisition_key=:key AND status NOT IN ('ready','failed','cancelled') ORDER BY key""",
                {"key": group["key"]}):
            with operation_lock(knowledge.state_path, tasks.root / (row["key"] + ".lock"), "knowledge-user-task", row["key"]) as check:
                tasks._flush_controls(row["key"], check)
    for kind, table in (("overview", "knowledge_overviews"), ("synthesis", "knowledge_syntheses")):
        child = knowledge._overviews() if kind == "overview" else knowledge._syntheses()
        rows = knowledge.db.execute(f"""SELECT t.key,t.request_json,t.scope_json FROM {table} t
            WHERE {_reading_owner(knowledge.db.dialect, kind, group)} AND t.status NOT IN ('ready','cancelled','failed','unavailable')
            ORDER BY t.key""", {"group": group["key"]})
        for row in rows:
            key = child._keys(json.loads(row["request_json"]), json.loads(row["scope_json"]))[2] if kind == "overview" else row["key"]
            with operation_lock(knowledge.state_path, child.root / (key + ".lock"), "knowledge-" + kind, key):
                pass
