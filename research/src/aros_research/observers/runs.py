"""Observer execution uses the native Harness and a separate token allowance."""
from __future__ import annotations

from copy import deepcopy
import json

from aros_research.core import models
from aros_research.core.service import TERMINAL
from aros_research.core.store import encode, identity, now
from aros_research.external_tools import ExternalTools

ACTORS = {"progress": "Memory/Progress", "copilot": "Copilot"}
READ_TOOLS = ("read", "list", "image", "search")


def read_tools(service):
    catalog = service.tool_catalog() if service.tool_catalog else []
    return [tool for tool in catalog if tool["name"] in READ_TOOLS]


def with_output_limit(model, maximum):
    """Use the common cap without leaving a native-body override of that cap."""
    model = deepcopy(model)
    body = model.get("extra_body", {})
    for key in ("max_tokens", "max_completion_tokens", "max_output_tokens"):
        body.pop(key, None)
    for section, field in (("generationConfig", "maxOutputTokens"), ("inferenceConfig", "maxTokens"),
                           ("options", "num_predict")):
        if isinstance(body.get(section), dict):
            body[section].pop(field, None)
    model["max_output_tokens"] = maximum
    return model


def create(service, session_id, *, role, owner_id, messages, tools=(), model=None,
           fallback_models=None, max_output=None, budget=None, context_policy=None,
           source_spec=None, allowed_tools=None, write_roots=(), checkpoint=None,
           finalization=None, native_tools=(), follow_session_control=False):
    """Reserve a frozen native Run in the caller's transaction; advance submits it.

    Native tools are discovered before entering the caller's writer transaction.
    A mirror keeps the original tool definitions and cwd. Execution permissions
    and its own write area are independent of those model-visible definitions.
    """
    session = service.store.require("research_sessions", session_id)
    run_id = identity("run")
    if model is None:
        model, inherited_fallbacks = models.resolve(service, session_id, ACTORS[role])
        if fallback_models is None:
            fallback_models = inherited_fallbacks
    fallback_models = list(fallback_models or [])
    if max_output is not None:
        model = with_output_limit(model, max_output)
        fallback_models = [with_output_limit(item, max_output) for item in fallback_models]
    spec = dict(source_spec or {})
    # Observer work has its own allowance and never joins the Main budget group.
    spec.pop("budget_group_id", None)
    spec.update(run_id=run_id, scope=json.loads(session["scope"]),
                domain={"kind": "observer", "id": owner_id, "session_id": session_id},
                model=model, fallback_models=fallback_models, messages=messages,
                budget=budget or {}, write_scope={"roots": list(write_roots)})
    if follow_session_control:
        spec["domain"]["follow_session_control"] = True
    spec.setdefault("workspace_root", session["workspace_root"])
    spec.setdefault("working_directory", session["working_directory"])
    if source_spec is None:
        from aros_research.core.execution_target import read
        target = read(service, session_id)
        if target:
            spec["execution_target"] = target
        spec["tools"] = [*native_tools, *tools]
        spec["external_tools"] = [tool["name"] for tool in tools]
    elif tools:
        raise ValueError("A mirrored Run retains its source tool definitions")
    if allowed_tools is not None:
        spec["allowed_tools"] = list(allowed_tools)
    if context_policy is not None:
        spec["context_policy"] = context_policy
    if finalization is not None:
        spec["finalization"] = finalization
    service.db.execute("""INSERT INTO research_observer_runs
        (run_id,session_id,role,owner_id,spec,status,checkpoint,created_at)
        VALUES(:run,:session,:role,:owner,:spec,'pending_create',:checkpoint,:created)""",
        {"run": run_id, "session": session_id, "role": role, "owner": owner_id,
         "spec": encode(spec), "checkpoint": encode(checkpoint or {}), "created": now()})
    return run_id


def error_view(value):
    if not value:
        return None
    return {"message": value.get("message", encode(value)) if isinstance(value, dict) else str(value)}


def outcome(snapshot):
    result = {key: snapshot.get(key) for key in
              ("status", "revision", "context_version", "result", "error", "waiting_reason", "model_index", "pending_model_update")}
    result["spec"] = {"model": snapshot["spec"]["model"], "fallback_models": snapshot["spec"].get("fallback_models", [])}
    return result


def submit(service, row):
    spec = json.loads(row["spec"])
    if row["role"] == "copilot":
        for root in spec["write_scope"]["roots"]:
            service.gateway.ensure_directory(root)
    return service.gateway.create(spec, "observer-create:" + row["run_id"])


def advance(service, run_id, handlers):
    """Submit or observe native work and deliver its tools."""
    row = service.store.one("SELECT * FROM research_observer_runs WHERE run_id=:run", {"run": run_id})
    if row["status"] in TERMINAL:
        return json.loads(row["snapshot"])
    checkpoint = json.loads(row["checkpoint"])
    if row["status"] == "pending_create":
        snapshot = submit(service, row)
    else:
        snapshot = service.gateway.get(run_id)
    if ExternalTools(service.gateway, handlers, state_path=service.db.target).advance(snapshot):
        snapshot = service.gateway.get(run_id)
    recover = getattr(service, "observer_recovery", None)
    if recover:
        snapshot, checkpoint = recover(snapshot, checkpoint)
    observe(service, row, snapshot, checkpoint=checkpoint)
    return {**outcome(snapshot), "context_recovery": checkpoint.get("context_recovery")}


def observe(service, row, snapshot, *, checkpoint=None):
    """Save the observed native boundary without changing the frozen input."""
    run_id = row["run_id"]
    terminal = snapshot["status"] in TERMINAL
    usage = service.gateway.usage(run_id) if terminal else None
    with service.store.transaction(row["session_id"]):
        current = service.store.one("SELECT snapshot FROM research_observer_runs WHERE run_id=:run", {"run": run_id})
        saved = json.loads(current["snapshot"] or "null")
        if saved and saved["revision"] > snapshot["revision"]:
            return
        from aros_research.trace_files import enqueue_native
        enqueue_native(service, snapshot, through_event=snapshot.get("last_event_seq"),
                       actor=ACTORS[row["role"]], target_session_id=row["session_id"])
        service.db.execute("""UPDATE research_observer_runs SET status=:status,snapshot=:snapshot,
            checkpoint=COALESCE(:checkpoint,checkpoint),usage=COALESCE(:usage,usage),finished_at=:finished
            WHERE run_id=:run AND status NOT IN ('completed','failed','cancelled')""",
            {"status": snapshot["status"], "snapshot": encode(outcome(snapshot)),
             "checkpoint": encode(checkpoint) if checkpoint is not None else None, "usage": encode(usage) if usage is not None else None,
             "finished": now() if terminal else None, "run": run_id})
        if row["role"] == "copilot" and (not saved or saved["revision"] != snapshot["revision"]):
            service.store.event(row["session_id"], "copilot_updated", {"message_id": row["owner_id"], "run_id": run_id})


def usage(service, session_id, *, human_user_id=None):
    """Observer tokens remain separate from Main; each human sees their side chat."""
    totals = {}
    human = "" if human_user_id is None else human_user_id
    for row in service.store.all("""SELECT r.role,r.usage FROM research_observer_runs r
        WHERE r.session_id=:session AND r.usage IS NOT NULL AND (r.role<>'copilot' OR EXISTS(
            SELECT 1 FROM research_observer_copilot_messages m WHERE m.run_id=r.run_id
            AND COALESCE(m.human_user_id,'')=:human))""", {"session": session_id, "human": human}):
        value = json.loads(row["usage"])
        total = totals.setdefault(row["role"], {"runs": 0, "known_input_tokens": 0,
                                                "known_output_tokens": 0, "unknown_attempts": 0})
        total["runs"] += 1
        total["known_input_tokens"] += value.get("known_input_tokens", 0)
        total["known_output_tokens"] += value.get("known_output_tokens", 0)
        total["unknown_attempts"] += len(value.get("unknown_attempt_ids", []))
    return totals
