"""Name the existing research control unit Agent Loop, preserving its identity."""
import json

from alembic import op
import sqlalchemy as sa

revision = "research_0030"
down_revision = "research_0029"
branch_labels = None
depends_on = None


# Frozen control envelopes for this migration. Do not visit authored messages,
# tool arguments, Meta-Traces or original source records.
FIELDS = {
    "cycle": "loop", "cycle_id": "loop_id", "current_cycle": "current_loop", "cycles": "loops",
    "cycle_status": "loop_status", "cycle_max_steps": "loop_max_steps",
    "source_cycle_id": "source_loop_id", "cycle_completed": "loop_completed",
    "next_cycle_id": "next_loop_id",
    "cycle_context": "loop_context", "initial_cycle_status": "initial_loop_status",
}
CHILDREN = {"domain", "parent", "spec", "snapshot", "handoff", "condition", "observed",
            "budget", "changes", "loop", "loop_context", "authorization", "session", "request", "terminal_review"}
COLLECTIONS = {"loops", "steps", "runs", "items", "pending_commits", "support"}


def _metadata(value):
    if not isinstance(value, dict):
        return value
    result = dict(value)
    for old, new in FIELDS.items():
        if old in result:
            result.setdefault(new, result.pop(old))
    if result.get("action") == "start_cycle":
        result["action"] = "start_loop"
    for key in CHILDREN:
        if key in result:
            result[key] = _metadata(result[key])
    for key in COLLECTIONS:
        if isinstance(result.get(key), list):
            result[key] = [_metadata(item) for item in result[key]]
    return result


def _records(table, key, columns):
    connection = op.get_bind()
    names = ",".join((key, *columns))
    rows = connection.execute(sa.text(f"SELECT {names} FROM {table}"))
    for row in rows:
        changes = {}
        for name in columns:
            if row._mapping[name] is None:
                continue
            original = json.loads(row._mapping[name])
            current = _metadata(original)
            if current != original:
                changes[name] = json.dumps(current, ensure_ascii=False, sort_keys=True, separators=(",", ":"))
        if changes:
            assignments = ",".join(f"{name}=:{name}" for name in changes)
            connection.execute(sa.text(f"UPDATE {table} SET {assignments} WHERE {key}=:identity"),
                               {**changes, "identity": row._mapping[key]})


def upgrade():
    op.rename_table("research_cycles", "research_loops")
    for table, old, new in (
        ("research_sessions", "current_cycle", "current_loop"),
        ("research_steps", "cycle_id", "loop_id"),
        ("research_support_work", "cycle_id", "loop_id"),
        ("research_waits", "initial_cycle_status", "initial_loop_status"),
    ):
        op.execute(f"ALTER TABLE {table} RENAME COLUMN {old} TO {new}")
    op.drop_index("research_one_cycle", table_name="research_loops")
    op.create_index("research_one_loop", "research_loops", ["session_id"], unique=True,
                    sqlite_where=sa.text("status='active'"), postgresql_where=sa.text("status='active'"))
    op.drop_index("research_support_cycle", table_name="research_support_work")
    op.create_index("research_support_loop", "research_support_work", ["session_id", "loop_id"])
    for table, key, fields in (
        ("research_runs", "id", ("spec", "snapshot")),
        ("research_outbox", "seq", ("payload",)),
        ("research_waits", "id", ("condition", "result")),
        ("research_run_contexts", "run_id", ("checkpoint",)),
        ("research_steps", "id", ("checkpoint",)),
    ):
        _records(table, key, fields)


def downgrade():
    raise NotImplementedError("Keep existing Agent Loop identities and retained research")
