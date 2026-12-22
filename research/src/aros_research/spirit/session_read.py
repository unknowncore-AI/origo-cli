"""On-demand Session facts for Main tools, without rebuilding a research context."""
import json


def read(service, session_id, arguments, run):
    from aros_research.core.allowance import model_usage
    from aros_research.core.models import configuration
    from aros_research.core.model_view import applications
    from aros_research.core.modes import view as mode_view
    from .control import _available_models, _model_selection

    spec = json.loads(run["spec"])
    declared = next((tool["input_schema"].get("properties", {}) for tool in spec.get("tools", [])
                     if tool["name"] == "session"), {})
    pageable = "before" in declared and "limit" in declared
    limit, before = arguments.get("limit", 10), arguments.get("before")
    if type(limit) is not int or not 1 <= limit <= 50:
        raise ValueError("Select between 1 and 50 human messages")
    if before is not None and (type(before) is not int or before < 1):
        raise ValueError("before must be a human message sequence")
    if arguments.get("view", "research") not in {"research", "models"}:
        raise ValueError("Session read view must be research or models")
    session = service.store.require("research_sessions", session_id)
    goal = service.store.one("SELECT goal FROM research_goals WHERE session_id=:session AND revision=:revision",
        {"session": session_id, "revision": session["goal_revision"]})["goal"]
    content = {key: session[key] for key in ("original_goal", "goal_revision", "mode", "paused", "cancelled")}
    content["goal"] = goal
    if content["original_goal"] == goal:
        content.pop("original_goal")
    used = service._step_count(session_id)
    content["budget"] = {"max_steps": session["max_steps"], "steps_used": used,
        "steps_remaining": None if session["max_steps"] is None else max(0, session["max_steps"] - used),
        "max_total_tokens": session["max_total_tokens"]}
    loop = service.store.one("SELECT id,stage,mode,max_steps FROM research_loops WHERE id=:id", {"id": session["current_loop"]})
    if loop:
        loop_used = service.store.one("SELECT COUNT(*) AS n FROM research_steps WHERE loop_id=:id", {"id": loop["id"]})["n"]
        content["budget"]["loop"] = {"stage": loop["stage"], "max_steps": loop["max_steps"], "steps_used": loop_used,
            "steps_remaining": None if loop["max_steps"] is None else max(0, loop["max_steps"] - loop_used)}
    group = service.store.one("SELECT group_id FROM research_budget_groups WHERE session_id=:session", {"session": session_id})
    if group:
        current = service.gateway.budget_group(group["group_id"])
        usage = current.get("usage")
        if usage is None:
            usage = service._usage(session_id)
        content["budget"]["max_total_tokens"] = current.get("max_total_tokens")
    else:
        usage = service._usage(session_id)
    content["usage"] = model_usage(usage)
    content["budget"]["known_tokens_used"] = content["usage"]["known_total_tokens"]
    params = {"session": session_id, "limit": limit + 1}
    boundary = ""
    if before is not None:
        params["before"] = before
        boundary = " AND seq<:before"
    rows = service.store.all("SELECT id,seq,kind,recipient,content,human_user_id FROM research_messages "
        "WHERE session_id=:session AND actor='human' AND kind!='mode_revision'" + boundary + " ORDER BY seq DESC"
        + (" LIMIT :limit" if pageable else ""), params)
    page = rows[:limit] if pageable else rows
    from aros_research.core.decisions import annotate
    annotate(service, session_id, page, for_model=True)
    content["human_messages"] = [{**row, "content": json.loads(row["content"])} for row in reversed(page)]
    content["next_before"] = rows[limit - 1]["seq"] if pageable and len(rows) > limit else None
    content["mode_selection"] = mode_view(service, session_id)
    inquiries = service.store.all("""SELECT id,session_id,question,actor,step_id FROM research_decisions
        WHERE session_id=:session AND status='open' ORDER BY created_at,id""", {"session": session_id})
    if inquiries:
        from aros_research.core.active_numbers import short_ref
        from aros_research.core.decisions import records
        content["open_inquiries"] = [{"inquiry_id": short_ref(item), "question": item["question"]}
            for item in records(service, inquiries)]
    # A retained Run keeps its old tool contract until its next context boundary.
    if arguments.get("view") == "models" or "view" not in declared:
        content["model_selection"] = _model_selection(configuration(service, session_id))
        content["model_selection"]["applications"] = applications(service, session_id)
        content["available_models"] = _available_models(service)
    return content
