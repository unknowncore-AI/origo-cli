"""Exact Research ownership for lifecycle purge.

The lifecycle owner quiesces writers, locks the selected Sessions/projects and
affected groups, and refreshes this plan before cleanup. This module performs
no migrations, file/gateway I/O, transaction management or external-domain
cleanup. In particular, purge receipts and the Harness spending ledger are not
Research-owned disposable records.
"""
import json

import sqlalchemy as sa
from sqlalchemy.dialects.postgresql import JSONB

from .core.store import encode, now
from .storage.sql import json_text


def _table(name, *columns):
    return sa.table("research_" + name, *(sa.column(key) for key in columns))


def _batches(values):
    values = sorted(set(values))
    for start in range(0, len(values), 400):
        yield values[start:start + 400]


def _rows(db, name, columns, key, values):
    table = _table(name, *dict.fromkeys((*columns, key)))
    return [dict(row) for batch in _batches(values) for row in db.execute(
        sa.select(*(table.c[column] for column in columns)).where(table.c[key].in_(batch)))]


def _ids(db, name, key, values, column="id"):
    return sorted({row[column] for row in _rows(db, name, (column,), key, values)})


def _json(db, column, *path):
    return sa.literal_column(json_text(db.dialect, column, *path), type_=sa.Text())


def _array(db, column):
    return (sa.func.jsonb_array_elements(sa.cast(column, JSONB)) if db.dialect == "postgresql"
            else sa.func.json_each(column)).table_valued("value").alias("delivery")


def _delivery_ids(db, name, sessions):
    table = _table(name, "id", "deliveries")
    delivery = _array(db, table.c.deliveries)
    return sorted({row[0] for batch in _batches(sessions) for row in db.execute(
        sa.select(table.c.id).where(sa.select(1).select_from(delivery).where(
            _json(db, "delivery.value", "session_id").in_(batch)).exists()))})


# These are owning request fields, not arbitrary mentions or source references.
_SESSION_COMMANDS = (
    "start_loop", "revise_goal", "align_goal", "message", "decision", "pause", "resume", "cancel",
    "retry_step", "revise_mode", "configure_models", "revise_instructions",
    "configure_context_policy", "update_budget", "context_request",
    "step_explanation_config", "move_session_project", "session_metadata",
    "session_configuration_source", "response_to_message", "spirit", "main_dialogue",
    "branch", "spirit_memory_config", "spirit_memory", "spirit_memory_revise",
    "material_overview", "material_synthesis", "upgrade_history_capture",
)


def _command_ids(db, selected):
    commands = _table("commands", "id", "operation", "request", "result")
    found = set()

    def match(operations, field, values, *path, condition=None):
        for batch in _batches(values):
            predicate = sa.and_(commands.c.operation.in_(operations),
                                _json(db, "research_commands." + field, *path).in_(batch))
            if condition is not None:
                predicate = sa.and_(predicate, condition)
            found.update(row[0] for row in db.execute(sa.select(commands.c.id).where(predicate)))

    match(_SESSION_COMMANDS, "request", selected["session_ids"], "session_id")
    # Creation/import IDs may be generated; their result owns the destination.
    match(("create_session", "continue_v08"), "result", selected["session_ids"], "id")
    match(("resolve_decision",), "request", selected["decision_ids"], "decision_id")
    match(("merge_branch",), "request", selected["branch_ids"], "branch_id")
    match(("message_outputs",), "request", selected["message_ids"], "message_id")
    match(("group_exchange",), "request", selected["message_ids"], "source_message_id")
    match(("spirit_memory_input", "spirit_memory_retry"), "request",
          selected["spirit_memory_job_ids"], "job_id")
    match(("spirit_completion",), "result", selected["run_ids"], "run_id")
    match(("retry_spirit_completion",), "request", selected["run_ids"], "run_id")
    match(("session_action",), "result", selected["loop_ids"], "loop_id")
    match(("save_group",), "result", selected["group_ids"], "id")
    match(("group_message", "group_control", "group_exchange"), "request", selected["group_ids"], "group_id")
    project_ids = [selected["project_id"]] if selected["project_id"] else []
    match(("save_project",), "result", project_ids, "id")
    for kind, values in (("session", selected["session_ids"]), ("project", project_ids)):
        match(("research_lifecycle",), "request", values, "id", condition=sa.and_(
            _json(db, "research_commands.request", "kind") == kind,
            _json(db, "research_commands.request", "action").in_(("delete", "restore"))))
    # This receipt predates explicit owner fields. Its final component is an
    # integer revision, so a colon-containing Session ID cannot match a prefix.
    for sid in selected["session_ids"]:
        prefix = "memory-revision-feedback:" + sid
        for row in db.execute(sa.select(commands.c.id).where(
                commands.c.operation == "memory_revision_feedback",
                commands.c.id.startswith(prefix + ":", autoescape=True))):
            owner, _, revision = row[0].rpartition(":")
            if owner == prefix and revision.isascii() and revision.isdecimal():
                found.add(row[0])
    return sorted(found)


def _workspace_snapshots(db, selected):
    step_owners = {row["id"]: row["session_id"] for row in
                   _rows(db, "steps", ("id", "session_id"), "id", selected["step_ids"])}
    run_owners = {row["run_id"]: row["session_id"] for row in selected["runs"]}
    refs = _rows(db, "workspace_snapshots", ("step_id", "run_id", "reference"),
                 "step_id", selected["step_ids"])
    seen = {(row["step_id"], row["run_id"]) for row in refs}
    for row in _rows(db, "workspace_snapshots", ("step_id", "run_id", "reference"),
                     "run_id", selected["run_ids"]):
        if (row["step_id"], row["run_id"]) not in seen:
            refs.append(row)
    for row in refs:
        row["reference"] = json.loads(row["reference"])
        row["source"] = "research_workspace_snapshots.reference"
        row["session_id"] = run_owners.get(row["run_id"]) or step_owners[row["step_id"]]
    steps = _table("steps", "id", "session_id", "run_id", "checkpoint")
    checkpoint = _json(db, "research_steps.checkpoint", "workspace_snapshot")
    for batch in _batches(selected["session_ids"]):
        for row in db.execute(sa.select(steps.c.id, steps.c.run_id, checkpoint.label("reference")).where(
                steps.c.session_id.in_(batch), checkpoint.is_not(None))):
            refs.append({"step_id": row["id"], "run_id": row["run_id"],
                         "session_id": step_owners[row["id"]],
                         "reference": json.loads(row["reference"]),
                         "source": "research_steps.checkpoint.workspace_snapshot"})
    candidates = sorted({row["reference"]["snapshot_id"] for row in refs})
    retained = {key: [] for key in candidates}

    def references(name, field, *path):
        table = _table(name, "session_id", field)
        expression = _json(db, "research_" + name + "." + field, *path)
        for batch in _batches(candidates):
            for row in db.execute(sa.select(table.c.session_id, expression.label("snapshot_id")).where(
                    expression.in_(batch))):
                if row["session_id"] not in selected["session_ids"]:
                    retained[row["snapshot_id"]].append({"session_id": row["session_id"],
                        "source": "research_" + name + "." + ".".join((field, *path))})

    references("steps", "checkpoint", "workspace_snapshot", "snapshot_id")
    contexts = _table("run_contexts", "run_id", "checkpoint")
    runs = _table("runs", "id", "session_id")
    context_snapshot = _json(db, "research_run_contexts.checkpoint", "workspace_snapshot", "snapshot_id")
    for batch in _batches(candidates):
        for row in db.execute(sa.select(contexts.c.run_id, runs.c.session_id,
                context_snapshot.label("snapshot_id")).select_from(
                contexts.join(runs, runs.c.id == contexts.c.run_id)).where(context_snapshot.in_(batch))):
            if row["session_id"] not in selected["session_ids"]:
                retained[row["snapshot_id"]].append({"session_id": row["session_id"], "run_id": row["run_id"],
                    "source": "research_run_contexts.checkpoint.workspace_snapshot.snapshot_id"})
    for path in (("origin", "snapshot_id"), ("checkpoint", "workspace_snapshot", "snapshot_id"),
                 ("restored_files", "snapshot_id")):
        references("inherited_context", "payload", *path)
    captures = _table("workspace_snapshots", "step_id", "run_id", "reference")
    snapshot_id = _json(db, "research_workspace_snapshots.reference", "snapshot_id")
    for batch in _batches(candidates):
        for row in db.execute(sa.select(captures.c.step_id, captures.c.run_id,
                steps.c.session_id, snapshot_id.label("snapshot_id")).select_from(
                captures.join(steps, steps.c.id == captures.c.step_id)).where(snapshot_id.in_(batch))):
            if row["session_id"] not in selected["session_ids"]:
                retained[row["snapshot_id"]].append({"session_id": row["session_id"],
                    "step_id": row["step_id"], "run_id": row["run_id"],
                    "source": "research_workspace_snapshots.reference"})
    # A pending historical fork has not copied its checkpoint/native context yet.
    forks = _table("forks", "command_id", "session_id", "request", "state")
    source_step = _json(db, "research_forks.request", "step_id")
    selected["pending_forks"] = []
    for batch in _batches(selected["step_ids"]):
        for row in db.execute(sa.select(forks.c.command_id, forks.c.session_id, source_step.label("step_id")).where(
                source_step.in_(batch), forks.c.state != "completed")):
            if row["session_id"] not in selected["session_ids"]:
                selected["pending_forks"].append(dict(row))
                for ref in refs:
                    if ref["step_id"] == row["step_id"]:
                        retained[ref["reference"]["snapshot_id"]].append({"session_id": row["session_id"],
                            "step_id": row["step_id"], "source": "research_forks.request.step_id"})
    selected.update(workspace_snapshot_refs=refs, workspace_snapshot_ids=candidates,
        retained_workspace_snapshots=[{"snapshot_id": key, "references": entries}
                                      for key, entries in retained.items() if entries],
        purge_workspace_snapshot_ids=[key for key, entries in retained.items() if not entries])
    selected["snapshot_ids"] = selected["purge_workspace_snapshot_ids"]
    selected["retained_snapshot_ids"] = [key for key, entries in retained.items() if entries]
    selected["snapshots"] = [dict(session_id=sid, snapshot_id=snapshot_id, relative_path=relative_path)
        for sid, snapshot_id, relative_path in sorted({
            (row["session_id"], row["reference"]["snapshot_id"], row["reference"]["relative_path"])
            for row in refs if row["reference"]["snapshot_id"] in selected["snapshot_ids"]})]


def plan(service, session_ids, project_id=None):
    """Read a JSON-serializable plan; absent IDs are valid for idempotent retry.

    Project membership must already have been selected by lifecycle. A partial
    or unrelated selection is rejected instead of implicitly widening a purge.
    Snapshot candidates are not file-deletion authorization: the caller also
    checks managed roots and references in the other owning domains.
    """
    db = service.db
    selected = {"session_ids": sorted(set(session_ids)), "project_id": project_id, "group_ids": []}
    if project_id:
        project = service.store.one("SELECT * FROM research_projects WHERE id=:id", {"id": project_id})
        if project:
            members = service.lifecycle._members(project_id)
            existing = _ids(db, "sessions", "id", selected["session_ids"])
            if existing != members:
                raise ValueError("Project purge must select exactly its current owned Sessions")
            groups = _table("groups", "id", "project_id", "user_id", "workspace_id")
            selected["group_ids"] = sorted(row[0] for row in db.execute(sa.select(groups.c.id).where(
                groups.c.project_id == project_id, groups.c.user_id == project["user_id"],
                groups.c.workspace_id == project["workspace_id"])))
    for key, table in (("loop_ids", "loops"), ("step_ids", "steps"), ("run_ids", "runs"),
                       ("message_ids", "messages"), ("decision_ids", "decisions"), ("branch_ids", "branches"),
                       ("spirit_memory_job_ids", "spirit_memory_jobs"), ("dialogue_capture_ids", "dialogue_captures"),
                       ("support_work_ids", "support_work"), ("notification_ids", "notifications"),
                       ("context_request_ids", "context_requests"), ("progress_job_ids", "progress_jobs"),
                       ("copilot_message_ids", "observer_copilot_messages")):
        selected[key] = _ids(db, table, "session_id", selected["session_ids"])
    selected["trace_export_ids"] = sorted(row["command_id"] for row in _rows(db, "outbox",
        ("command_id", "operation"), "session_id", selected["session_ids"]) if row["operation"] == "trace_export")
    selected["notification_delivery_ids"] = _ids(db, "notification_deliveries", "notification_id", selected["notification_ids"])
    selected["group_control_ids"] = _ids(db, "group_controls", "group_id", selected["group_ids"])
    runs = _table("runs", "id", "session_id", "control_data")
    scope = _json(db, "research_runs.control_data", "spec", "scope")
    selected["runs"] = [{"run_id": row["id"], "session_id": row["session_id"],
                         "scope": json.loads(row["scope"]) if row["scope"] is not None else None}
                        for batch in _batches(selected["session_ids"]) for row in db.execute(
                            sa.select(runs.c.id, runs.c.session_id, scope.label("scope"))
                            .where(runs.c.session_id.in_(batch)).order_by(runs.c.id))]
    observer_scope = _json(db, "research_observer_runs.spec", "scope")
    observers = _table("observer_runs", "run_id", "session_id", "spec")
    for batch in _batches(selected["session_ids"]):
        for row in db.execute(sa.select(observers.c.run_id, observers.c.session_id, observer_scope.label("scope"))
                              .where(observers.c.session_id.in_(batch)).order_by(observers.c.run_id)):
            selected["runs"].append({"run_id": row["run_id"], "session_id": row["session_id"],
                                     "scope": json.loads(row["scope"]) if row["scope"] is not None else None})
    selected["retained_step_references"] = [row for row in
        _rows(db, "runs", ("id", "session_id", "step_id"), "step_id", selected["step_ids"])
        if row["session_id"] not in selected["session_ids"]]
    selected["native_snapshots"] = _rows(db, "native_snapshots", ("id", "run_id", "revision"),
                                          "session_id", selected["session_ids"])
    selected["native_snapshot_ids"] = sorted(row["id"] for row in selected["native_snapshots"])
    selected["group_exchange_ids"] = sorted(set(
        _ids(db, "group_exchanges", "source_message_id", selected["message_ids"]) +
        _ids(db, "group_exchanges", "group_id", selected["group_ids"])))
    selected["group_delivery_ids"] = {name: _delivery_ids(db, name, selected["session_ids"])
                                       for name in ("group_messages", "group_exchanges")}
    selected["affected_group_ids"] = sorted(set(selected["group_ids"] +
        _ids(db, "group_members", "session_id", selected["session_ids"], "group_id") +
        [row["group_id"] for name, ids in selected["group_delivery_ids"].items()
         for row in _rows(db, name, ("group_id",), "id", ids)] +
        [row["group_id"] for row in _rows(db, "group_exchanges", ("group_id",), "id", selected["group_exchange_ids"])]))
    selected["command_ids"] = _command_ids(db, selected)
    _workspace_snapshots(db, selected)
    owners = {("session", sid) for sid in selected["session_ids"]}
    owners.update(("session", row["session_id"]) for row in selected["retained_step_references"])
    owners.update(("group", gid) for gid in selected["affected_group_ids"])
    for row in _rows(db, "sessions", ("scope",), "id", selected["session_ids"]):
        current_project = json.loads(row["scope"]).get("project_id")
        if current_project:
            owners.add(("project", current_project))
    if project_id:
        owners.add(("project", project_id))
    selected["owners"] = [list(owner) for owner in sorted(owners)]
    return selected


def cleanup(service, plan):
    """Delete only Research-owned rows inside the caller's existing transaction.

    No refund is issued: local usage rows are Run projections, while permanent
    spending remains in Harness. Repeating this with the same plan is harmless.
    research_purges/research_purge_sessions (0020) belong to lifecycle, not here.
    """
    db = service.db
    if not db.in_transaction:
        raise RuntimeError("Research purge cleanup requires the lifecycle transaction")
    if plan["pending_forks"]:
        raise ValueError("Another Session's unfinished historical fork still needs this research")

    def remove(name, key, values):
        table = _table(name, key)
        for batch in _batches(values):
            db.execute(sa.delete(table).where(table.c[key].in_(batch)))

    sessions, groups = plan["session_ids"], plan["group_ids"]
    remove("group_exchanges", "id", plan["group_exchange_ids"])
    # Keep shared prose and other recipients, but do not leave a receipt that
    # dereferences a removed Session's reply. Only matching delivery arrays load.
    for name, ids in plan["group_delivery_ids"].items():
        table = _table(name, "id", "deliveries")
        for row in _rows(db, name, ("id", "deliveries"), "id", ids):
            old = json.loads(row["deliveries"])
            deliveries = [item for item in old if item["session_id"] not in sessions]
            if deliveries != old:
                db.execute(sa.update(table).where(table.c.id == row["id"]).values(deliveries=encode(deliveries)))
    controls = _ids(db, "group_controls", "group_id", groups)
    remove("group_control_deliveries", "control_id", controls)
    remove("group_control_deliveries", "session_id", sessions)
    remove("group_members", "session_id", sessions)
    for name in ("group_members", "group_messages", "group_controls", "group_versions"):
        remove(name, "group_id", groups)
    remove("groups", "id", groups)
    remove("notification_deliveries", "notification_id", plan["notification_ids"])
    remove("dialogue_payloads", "id", plan["dialogue_capture_ids"])
    remove("spirit_memory_inputs", "job_id", plan["spirit_memory_job_ids"])
    remove("support_results", "work_id", plan["support_work_ids"])
    for name in ("step_explanation_jobs", "progress_jobs", "progress_state", "observer_copilot_messages", "observer_runs"):
        remove(name, "session_id", sessions)
    for name in ("step_explanation_sources", "step_explanation_languages",
                 "step_explanation_config", "replies", "context_requests", "waits", "spirit_memory_jobs",
                 "branches", "native_snapshots", "dialogue_captures", "dialogue_cursors",
                 "notification_cursors", "notifications", "spirit_memory", "spirit_memory_config",
                 "spirit_memory_files", "support_work", "outbox", "messages", "decisions", "events",
                 "goals", "default_tools", "role_models", "budget_groups", "instruction_versions",
                 "instruction_files", "mode_versions", "session_metadata", "context_policies",
                 "forks", "legacy_imports", "inherited_context", "memory_publications",
                 "history_cursors", "inherited_history_cursors"):
        remove(name, "session_id", sessions)
    for name in ("usage_events", "run_cursors", "run_contexts", "budget_members"):
        remove(name, "run_id", plan["run_ids"])
    for name in ("workspace_snapshots", "environment_snapshots"):
        remove(name, "step_id", plan["step_ids"])
        remove(name, "run_id", plan["run_ids"])
    remove("commands", "id", plan["command_ids"])
    remove("runs", "id", plan["run_ids"])
    # Related work can cite a source Step without owning that Step. Preserve
    # its frozen spec.domain.step_id and history, releasing only the live FK.
    runs = _table("runs", "id", "step_id")
    for row in plan["retained_step_references"]:
        db.execute(sa.update(runs).where(runs.c.id == row["id"], runs.c.step_id == row["step_id"])
                   .values(step_id=None))
    remove("steps", "id", plan["step_ids"])
    remove("loops", "id", plan["loop_ids"])
    objects = [("session", sid) for sid in sessions]
    if plan["project_id"]:
        objects.append(("project", plan["project_id"]))
    for kind, ident in objects:
        db.execute("""INSERT INTO research_deleted_objects(kind,id,revision,deleted_at,batch_id)
            VALUES(:kind,:id,1,:stamp,NULL) ON CONFLICT(kind,id) DO UPDATE SET
            deleted_at=COALESCE(research_deleted_objects.deleted_at,excluded.deleted_at),batch_id=NULL""",
            {"kind": kind, "id": ident, "stamp": now()})
    remove("sessions", "id", sessions)
    if plan["project_id"]:
        remove("projects", "id", [plan["project_id"]])
