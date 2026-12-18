"""Small projections of the native events already consumed by Research."""
import json

from .core.store import encode
from .run_projection import snapshot_projection, spec_projection, step_projection, step_relay_sql
from .storage.sql import json_int, json_text


def backfill(service, run_id):
    owner = service.store.one("""SELECT r.session_id FROM research_runs r
        LEFT JOIN research_run_contexts c ON c.run_id=r.id
        LEFT JOIN research_steps s ON s.id=r.step_id AND s.run_id=r.id AND s.status='committed'
        WHERE r.id=:id
        AND (r.trace_spec IS NULL OR r.trace_snapshot IS NULL
             OR (c.run_id IS NOT NULL AND c.trace_checkpoint IS NULL)
             OR (s.id IS NOT NULL AND s.trace_record IS NULL))""", {"id": run_id})
    if owner is None:
        return
    with service.store.transaction(owner["session_id"]):
        missing = service.store.one("""SELECT r.trace_spec IS NULL AS spec,r.trace_snapshot IS NULL AS snapshot,
            c.run_id IS NOT NULL AND c.trace_checkpoint IS NULL AS checkpoint,
            s.id IS NOT NULL AND s.trace_record IS NULL AS step
            FROM research_runs r LEFT JOIN research_run_contexts c ON c.run_id=r.id
            LEFT JOIN research_steps s ON s.id=r.step_id AND s.run_id=r.id AND s.status='committed'
            WHERE r.id=:run""",
            {"run": run_id})
        if not missing or not any(missing.values()):
            return
        dialect = service.db.dialect
        checkpoint = "COALESCE(c.trace_checkpoint,c.checkpoint)"
        row = service.store.one(f"""SELECT r.actor,r.control_data,
            {json_text(dialect, checkpoint, 'purpose')} AS purpose,
            {json_text(dialect, checkpoint, 'after_step_id')} AS after_step_id,
            CASE WHEN {json_text(dialect, checkpoint, 'terminal_review')} IS NULL THEN 0 ELSE 1 END AS terminal_review
            FROM research_runs r LEFT JOIN research_run_contexts c ON c.run_id=r.id WHERE r.id=:run""",
            {"run": run_id})
        if missing["spec"] or missing["snapshot"]:
            control = json.loads(row["control_data"])
            spec = {"domain": control["spec"]["domain"], "title": None}
            if missing["spec"] and (row["actor"] in {"Knowledge", "Knowledge/Vision"}
                    or row["actor"].startswith("TTCS/")):
                original = service.store.one("SELECT spec FROM research_runs WHERE id=:run", {"run": run_id})
                spec["title"] = spec_projection(json.loads(original["spec"]), row["actor"])["title"]
            service.db.execute("""UPDATE research_runs SET trace_spec=COALESCE(trace_spec,:spec),
                trace_snapshot=COALESCE(trace_snapshot,:snapshot) WHERE id=:run""",
                {"run": run_id, "spec": encode(spec),
                 "snapshot": encode(snapshot_projection(control["snapshot"]))})
        if missing["checkpoint"]:
            service.db.execute("""UPDATE research_run_contexts SET trace_checkpoint=:trace
                WHERE run_id=:run AND trace_checkpoint IS NULL""",
                {"run": run_id, "trace": encode({"purpose": row["purpose"], "after_step_id": row["after_step_id"],
                    "terminal_review": True if row["terminal_review"] else None})})
        if missing["step"]:
            step = service.store.one(f"""SELECT s.id,{step_relay_sql(dialect, 's.meta_trace')} AS relay,
                {json_text(dialect, 's.checkpoint', 'outputs')} AS outputs
                FROM research_steps s JOIN research_runs r ON r.step_id=s.id AND s.run_id=r.id
                WHERE r.id=:run AND s.status='committed' AND s.trace_record IS NULL""", {"run": run_id})
            if step:
                service.db.execute("""UPDATE research_steps SET trace_record=:trace
                    WHERE id=:id AND trace_record IS NULL""", {"id": step["id"],
                    "trace": encode(step_projection({"Research-Relay": json.loads(step["relay"] or "null")},
                                                    json.loads(step["outputs"] or "null")))})


def advance(service, run_id):
    from .core.dispatch import TERMINAL, collect_usage, consume, refresh
    backfill(service, run_id)
    run = service.store.one("SELECT kind,status,consumed FROM research_runs WHERE id=:run", {"run": run_id})
    if run and run["kind"] == "auxiliary" and not run["consumed"] and run["status"] != "pending_create":
        from .support_results import observe_run
        if run["status"] not in TERMINAL:
            refresh(service, run_id)
        observe_run(service, run_id)
        if collect_usage(service, run_id):
            consume(service, run_id)
        return
    if run and run["kind"] != "auxiliary" and not run["consumed"] and run["status"] not in TERMINAL | {"pending_create"}:
        collect_usage(service, run_id)
        return
    if service.store.one("""SELECT r.id FROM research_runs r
        LEFT JOIN research_run_cursors c ON c.run_id=r.id
        WHERE r.id=:run AND r.kind='core' AND r.consumed=1 AND r.snapshot IS NOT NULL
            AND c.tool_event_seq IS NULL""", {"run": run_id}):
        collect_usage(service, run_id)


def observe(service, run_id, events):
    cursor = service.store.one("SELECT tool_count,tool_event_seq FROM research_run_cursors WHERE run_id=:run",
                               {"run": run_id})
    after = cursor["tool_event_seq"] if cursor else None
    fresh = [event for event in events if event["seq"] > (after or 0)]
    if not fresh:
        return
    count = cursor["tool_count"] if cursor else None
    if after in (None, 0):
        created = next((event for event in fresh if event["kind"] == "created"), None)
        # Imported prior work may not have native tool events. Retain unknown
        # rather than present only the post-import calls as the whole count.
        count = 0 if created and not created.get("data", {}).get("import_source") else None
    if count is not None:
        count += sum(len(event.get("data", {}).get("message", {}).get("tool_calls") or [])
                     for event in fresh if event["kind"] == "message_added"
                     and event.get("data", {}).get("message", {}).get("role") == "assistant")
    service.db.execute("""UPDATE research_run_cursors SET tool_count=:count,tool_event_seq=:through
        WHERE run_id=:run""", {"run": run_id, "count": count, "through": max(event["seq"] for event in fresh)})
    if count is not None and (not cursor or cursor["tool_count"] != count):
        owner = service.store.one("SELECT session_id FROM research_runs WHERE id=:id", {"id": run_id})
        service.store.event(owner["session_id"], "run_statistics_updated", {"run_id": run_id, "tool_count": count})


def pending(service, limit=16, *, positions=None):
    target = service.db.target
    position = positions.get(target) if positions is not None else None
    after, through = position if position else (None, None)
    if positions is not None and through is None:
        latest = service.store.one("SELECT created_at,id FROM research_runs ORDER BY created_at DESC,id DESC LIMIT 1")
        if latest:
            through = latest["created_at"], latest["id"]
    parameters = {"limit": limit}
    selected = ""
    if after:
        parameters.update(created=after[0], run=after[1])
        selected = " AND (r.created_at>:created OR (r.created_at=:created AND r.id>:run))"
    if through:
        parameters.update(through_created=through[0], through_run=through[1])
        selected += " AND (r.created_at<:through_created OR (r.created_at=:through_created AND r.id<=:through_run))"
    observed = json_int(service.db.dialect, "r.control_data", "snapshot", "last_event_seq")
    rows = service.store.all(f"""SELECT r.id,r.created_at FROM research_runs r
        LEFT JOIN research_run_contexts c ON c.run_id=r.id
        LEFT JOIN research_run_cursors events ON events.run_id=r.id
        WHERE (r.trace_spec IS NULL OR r.trace_snapshot IS NULL
            OR (c.run_id IS NOT NULL AND c.trace_checkpoint IS NULL)
            OR (r.kind='core' AND r.consumed=1 AND r.snapshot IS NOT NULL AND events.tool_event_seq IS NULL)
            OR (r.kind!='auxiliary' AND r.consumed=0 AND r.status NOT IN ('pending_create','completed','failed','cancelled')
                AND (events.tool_event_seq IS NULL OR COALESCE({observed},0)>events.tool_event_seq))
            OR (r.kind='auxiliary' AND r.consumed=0 AND r.status!='pending_create'))
        AND NOT EXISTS(SELECT 1 FROM research_deleted_objects d
            WHERE d.kind='session' AND d.id=r.session_id AND d.deleted_at IS NOT NULL)
        {selected} ORDER BY r.created_at,r.id LIMIT :limit""", parameters)
    steps = service.store.all(f"""SELECT r.id,r.created_at FROM research_steps s
        JOIN research_runs r ON r.id=s.run_id AND r.step_id=s.id
        WHERE s.status='committed' AND s.trace_record IS NULL
        AND NOT EXISTS(SELECT 1 FROM research_deleted_objects d
            WHERE d.kind='session' AND d.id=r.session_id AND d.deleted_at IS NOT NULL)
        {selected} ORDER BY r.created_at,r.id LIMIT :limit""", parameters)
    rows = sorted({row["id"]: row for row in (*rows, *steps)}.values(),
                  key=lambda row: (row["created_at"], row["id"]))[:limit]
    if positions is not None:
        if len(rows) == limit:
            positions[target] = (rows[-1]["created_at"], rows[-1]["id"]), through
        else:
            positions.pop(target, None)
    return [row["id"] for row in rows]


def step_counts(steps, runs):
    """Sum only Core work belonging to each Step, never its Spirit/support runs."""
    by_step = {}
    for run in runs:
        if run["kind"] == "core" and run.get("step_id"):
            by_step.setdefault(run["step_id"], []).append(run)
    for step in steps:
        owned = by_step.get(step["id"], [])
        for field in ("turn_count", "tool_count"):
            if owned and all(type(run.get(field)) is int for run in owned):
                step[field] = sum(run[field] for run in owned)
