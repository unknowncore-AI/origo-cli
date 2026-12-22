import json


SNAPSHOT_FIELDS = ("created_at", "updated_at", "waiting_reason", "stream_after_seq", "turn_count")


def spec_control_projection(spec):
    control = {key: spec.get(key) for key in ("scope", "domain", "working_directory", "budget_group_id", "budget")}
    control["external_tools"] = spec.get("external_tools", [])
    return control


def snapshot_control_projection(snapshot):
    if not snapshot:
        return {}
    value = {key: snapshot.get(key) for key in (
        *SNAPSHOT_FIELDS, "status", "revision", "last_event_seq")}
    error = snapshot.get("error")
    value["error_code"] = error.get("code") if error else None
    value["error"] = json.dumps(error, ensure_ascii=True, separators=(",", ":")) if error is not None else None
    value["spec"] = {"budget": (snapshot.get("spec") or {}).get("budget")}
    return value


def task_title(text, *, plain_text=False):
    if not text:
        return None
    if plain_text:
        title = text.removeprefix("Original delegated task:\n")
    else:
        try:
            body = json.loads(text)
        except (ValueError, TypeError):
            return None
        if not isinstance(body, dict):
            return None
        source = body.get("source")
        title = body.get("question") or body.get("title") or (source.get("title") if isinstance(source, dict) else None)
    if not isinstance(title, str) or not title.strip():
        return None
    title = " ".join(title.split())
    return title if len(title) <= 120 else title[:119].rstrip() + "…"


def spec_projection(spec, actor):
    title = None
    if actor in {"Knowledge", "Knowledge/Vision"} or actor.startswith("TTCS/"):
        messages = spec.get("messages", [])
        content = messages[1].get("content", []) if len(messages) > 1 else []
        text = content[0].get("text") if content else None
        title = task_title(text, plain_text=actor.startswith("TTCS/"))
    return {"domain": spec["domain"], "title": title}


def snapshot_projection(snapshot):
    return {key: snapshot.get(key) for key in SNAPSHOT_FIELDS} if snapshot else {}


def checkpoint_projection(checkpoint):
    return {"purpose": checkpoint.get("purpose"), "after_step_id": checkpoint.get("after_step_id"),
            "terminal_review": True if checkpoint.get("terminal_review") is not None else None}


def step_projection(record, outputs):
    from .context.meta_trace import research_relay
    return {"relay": research_relay(record), "outputs": outputs}


def step_relay_sql(dialect, expression):
    if dialect == "postgresql":
        return f"""CAST(CAST({expression} AS jsonb) -> CASE
            WHEN CAST({expression} AS jsonb) ? 'Research-Relay' THEN 'Research-Relay'
            ELSE 'Cell-Relay' END AS TEXT)"""
    return f"""json_quote(json_extract({expression},CASE
        WHEN json_type({expression},'$.\"Research-Relay\"') IS NOT NULL THEN '$.\"Research-Relay\"'
        ELSE '$.\"Cell-Relay\"' END))"""
