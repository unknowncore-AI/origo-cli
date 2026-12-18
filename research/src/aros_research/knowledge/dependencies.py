import json

from ..storage.sql import json_text
from ..support_results import model_blocker
from ._storage import identity, normalize_scope
from .control_state import reading_state_sql
from .request_tool import delegated_call


def _metadata(db, column, prefix=()):
    return ",".join(f"{json_text(db.dialect, column, *prefix, *path)} AS {name}" for name, path in (
        ("scope_json", ("scope",)), ("session_id", ("domain", "session_id")),
        ("loop_id", ("domain", "loop_id"))))


def _spec(row):
    return {"run_id": row["run_id"], "scope": json.loads(row["scope_json"]),
            "domain": {name: row[name] for name in ("session_id", "loop_id")}}


def _logical(knowledge, task_id, caller, research):
    db = knowledge.db
    row = db.execute(f"""SELECT n.run_id,{_metadata(db, 'n.spec_json')}
        FROM knowledge_agent_tasks t JOIN knowledge_tasks n ON n.task_id=t.current_task_id
        WHERE t.task_id=:task AND n.acknowledged=1 AND n.outcome_json IS NULL
          AND n.cancellation_json IS NULL""", {"task": task_id}).fetchone()
    if row is None:
        return []
    spec = _spec(row)
    if (not row["session_id"] or row["session_id"] != caller["domain"].get("session_id")
            or any(spec["scope"].get(key) != caller["scope"].get(key) for key in ("user_id", "workspace_id"))):
        return []
    if row["loop_id"] != caller["domain"].get("loop_id"):
        from ..preparatory_work import includes
        if research is None or not includes(research, row["session_id"], caller["domain"].get("loop_id"), row["loop_id"]):
            return []
    return [spec]


def _stages(knowledge, scope, operation, kind):
    db = knowledge.db
    key = identity([normalize_scope(scope), operation])
    held = reading_state_sql(db.dialect, kind, alias="o")
    if kind == "overview":
        query = f"""SELECT n.run_id,{_metadata(db, 'n.spec_json')}
            FROM knowledge_overviews o JOIN knowledge_overview_stages s ON s.task_key=o.key
            JOIN knowledge_tasks n ON n.task_id=s.run_task_id
            WHERE o.key=:key AND s.output_json IS NULL AND s.error_json IS NULL
              AND n.acknowledged=1 AND n.cancellation_json IS NULL AND {held}='active'"""
    else:
        query = f"""SELECT r.run_id,{_metadata(db, 'r.control_data', ('spec',))}
            FROM knowledge_syntheses o JOIN knowledge_synthesis_stages s ON s.task_key=o.key
            JOIN auxiliary_runs r ON r.run_id=s.run_id
            WHERE o.key=:key AND s.output_ref_json IS NULL AND s.error_json IS NULL
              AND r.snapshot IS NOT NULL AND {held}='active'"""
    runs = [_spec(row) for row in db.execute(query, {"key": key})]
    if kind == "synthesis":
        version = json_text(db.dialect, "o.request_json", "version")
        materials = json_text(db.dialect, "o.request_json", "materials")
        source = db.execute(f"""SELECT {materials} AS materials FROM knowledge_syntheses o
            WHERE o.key=:key AND COALESCE(CAST({version} AS INTEGER),1)<2 AND {held}='active'""",
            {"key": key}).fetchone()
        if source:
            from .synthesis_sources import job_id
            for index, material in enumerate(json.loads(source["materials"])):
                if not material.get("overview_ref"):
                    runs.extend(_stages(knowledge, scope, job_id(operation, index), "overview"))
    return runs


def pending_dependencies(gateway, state):
    if (state["status"] != "waiting" or state.get("waiting_reason") != "external_tools"
            or state.get("domain_status") in {"paused", "cancelled"} or state.get("interruption") is not None):
        return []
    run_id = state.get("run_id") or state["spec"]["run_id"]
    selected = []
    for call in gateway.pending_tools(run_id):
        if call["name"] != "knowledge":
            continue
        if "request" in call["arguments"]:
            try:
                call = delegated_call(call)
            except ValueError:
                continue
        args = call["arguments"]
        if not args.get("background") and args.get("action") in {"investigate", "interpret", "wait", "overview", "synthesize"}:
            selected.append(call)
    return selected


def model_blockers(knowledge, state, *, spec=None, research=None, calls=None):
    blockers, seen = {}, set()
    pending = [(state, spec or state.get("spec"), calls)]
    while pending:
        current, caller, calls = pending.pop()
        run_id = current.get("run_id") or (caller or {}).get("run_id")
        if not run_id or run_id in seen:
            continue
        seen.add(run_id)
        if current.get("domain_status") in {"paused", "cancelled"} or current.get("interruption") is not None:
            continue
        blocker = model_blocker(current)
        if blocker is not None:
            blockers[run_id] = {**blocker, "run_id": run_id}
            continue
        if current["status"] != "waiting" or current.get("waiting_reason") != "external_tools":
            continue
        from ..support_tool_errors import ToolFailures
        failures = ToolFailures(knowledge.state_path, run_id)
        tool_errors = (failures.blockers(current, knowledge.gateway.pending_tools(run_id))
                       if failures.held_calls() else [])
        if tool_errors:
            blockers.update(((item["run_id"], item["error"]["details"]["tool_call_id"]), item) for item in tool_errors)
            continue
        if caller is None:
            row = knowledge.db.execute(f"SELECT run_id,{_metadata(knowledge.db, 'spec_json')} "
                "FROM knowledge_tasks WHERE run_id=:run", {"run": run_id}).fetchone()
            if row is None:
                continue
            caller = _spec(row)
        for call in pending_dependencies(knowledge.gateway, current) if calls is None else calls:
            args = call["arguments"]
            action = args.get("action")
            operation = run_id + ":" + call["tool_call_id"]
            if action in {"investigate", "interpret", "wait"}:
                children = _logical(knowledge, args.get("task_id") if action == "wait" else operation, caller, research)
            elif action in {"overview", "synthesize"}:
                children = _stages(knowledge, caller["scope"], operation,
                                   "overview" if action == "overview" else "synthesis")
            else:
                continue
            for child in children:
                if child["run_id"] not in seen:
                    pending.append((knowledge.gateway.state(child["run_id"]), child, None))
    return list(blockers.values())


def operation_blockers(knowledge, scope, operation, kind, *, research=None):
    blockers = {}
    for spec in _stages(knowledge, scope, operation, kind):
        for item in model_blockers(knowledge, knowledge.gateway.state(spec["run_id"]), spec=spec, research=research):
            blockers[item["run_id"]] = item
    return list(blockers.values())
