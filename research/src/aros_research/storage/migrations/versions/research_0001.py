"""Research-owned state, explicit identities, and adoption of local SQLite data."""
from alembic import op
import sqlalchemy as sa

revision = "research_0001"
down_revision = "storage_0001"
branch_labels = None
depends_on = None


def schema(dialect):
    metadata = sa.MetaData()
    number = sa.BigInteger().with_variant(sa.Integer, "sqlite")

    def text(name, *, optional=False, default=None, ref=None):
        return sa.Column(name, sa.Text, *([sa.ForeignKey(ref)] if ref else []),
                         nullable=optional, server_default=default)

    def integer(name, *, optional=False, default=None):
        return sa.Column(name, number, nullable=optional, server_default=default)

    def table(name, *columns, primary=("id",), unique=()):
        if primary == ("seq",):
            columns = (sa.Column("seq", number, sa.Identity(), primary_key=True), *columns)
        elif dialect == "postgresql":
            columns = (*columns, sa.Column("rowid", sa.BigInteger, sa.Identity(), nullable=False, unique=True))
        constraints = ([] if primary == ("seq",) else [sa.PrimaryKeyConstraint(*primary)])
        constraints.extend(sa.UniqueConstraint(*names) for names in unique)
        return sa.Table(name, metadata, *columns, *constraints, sqlite_autoincrement=primary == ("seq",))

    def index(name, tab, *columns, unique=False, where=None):
        sa.Index(name, *(metadata.tables[tab].c[column] for column in columns), unique=unique,
                 sqlite_where=sa.text(where) if where else None,
                 postgresql_where=sa.text(where) if where else None)

    table("research_sessions", text("id"), text("original_goal"), integer("goal_revision"),
        text("scope"), text("workspace_root"), text("model"), text("tools"), text("mode"), text("instructions"),
        integer("max_steps"), integer("max_total_tokens", optional=True), text("current_cycle", optional=True),
        integer("paused", default="0"), integer("cancelled", default="0"), text("created_at"),
        text("working_directory", default="."))
    table("research_goals", text("session_id", ref="research_sessions.id"), integer("revision"), text("goal"),
        text("reason"), text("source_message_id", optional=True), text("created_at"), primary=("session_id", "revision"))
    table("research_default_tools", text("session_id", ref="research_sessions.id"), primary=("session_id",))
    index("research_sessions_listing", "research_sessions", "created_at", "id")
    table("research_cycles", text("id"), text("session_id", ref="research_sessions.id"), integer("ordinal"),
        integer("goal_revision"), text("mode"), integer("max_steps"), text("status"), text("next_role"),
        text("next_phase"), text("created_at"), unique=(("session_id", "ordinal"),))
    index("research_one_cycle", "research_cycles", "session_id", unique=True, where="status = 'active'")
    table("research_steps", text("id"), text("session_id", ref="research_sessions.id"),
        text("cycle_id", ref="research_cycles.id"), integer("ordinal"), text("role"), text("phase"),
        text("status"), text("run_id", optional=True), text("meta_trace", optional=True),
        text("artifacts", default="[]"), text("checkpoint"), text("error", optional=True), text("created_at"),
        text("committed_at", optional=True), unique=(("session_id", "ordinal"),))
    index("research_one_step", "research_steps", "session_id", unique=True, where="status NOT IN ('committed','cancelled')")
    table("research_runs", text("id"), text("session_id", ref="research_sessions.id"),
        text("step_id", optional=True, ref="research_steps.id"), text("actor"), text("kind"),
        text("parent_run_id", optional=True), text("spec"), text("snapshot", optional=True),
        integer("revision", default="-1"), text("status", default="pending_create"), integer("consumed", default="0"),
        text("usage", optional=True), text("created_at"))
    table("research_outbox", text("command_id"), text("session_id", ref="research_sessions.id"),
        text("run_id", optional=True), text("operation"), text("payload"), text("state", default="pending"),
        text("error", optional=True), text("created_at"), primary=("seq",), unique=(("command_id",),))
    index("research_outbox_pending", "research_outbox", "session_id", "state", "seq")
    table("research_messages", text("id"), text("session_id", ref="research_sessions.id"), text("actor"),
        text("recipient", optional=True), text("kind"), text("content"), text("step_id", optional=True),
        text("created_at"), text("source_run_id", optional=True), text("source_message_id", optional=True),
        primary=("seq",), unique=(("id",),))
    table("research_decisions", text("id"), text("session_id", ref="research_sessions.id"), text("actor"),
        text("step_id", optional=True), text("run_id", optional=True), text("tool_call_id", optional=True),
        text("question"), text("options"), integer("goal_revision"), text("status"), text("answer", optional=True),
        text("created_at"), text("resolved_at", optional=True))
    table("research_commands", text("id"), text("operation"), text("request"), text("result"))
    table("research_events", text("session_id", ref="research_sessions.id"), text("kind"), text("data"),
        text("created_at"), primary=("seq",))
    index("research_events_session", "research_events", "session_id", "seq")
    table("research_native_snapshots", text("id"), text("session_id", ref="research_sessions.id"), text("run_id"),
        integer("revision"), text("snapshot"), text("created_at"), unique=(("run_id", "revision"),))
    table("research_branches", text("id"), text("session_id", ref="research_sessions.id"), text("source_run_id"),
        text("snapshot_id", ref="research_native_snapshots.id"), text("run_id"), text("status"),
        text("receipt_message_id", optional=True), integer("prefix_length", default="0"),
        integer("owns_pause", default="0"), integer("control_epoch", default="0"), unique=(("run_id",),))
    table("research_spirit_memory", text("session_id", ref="research_sessions.id"), integer("revision"),
        text("run_id"), text("content"), text("artifacts"), text("created_at"),
        primary=("session_id", "revision"), unique=(("run_id",),))
    table("research_usage_events", text("run_id", ref="research_runs.id"), integer("seq"), text("usage", optional=True),
        primary=("run_id", "seq"))
    table("research_run_cursors", text("run_id", ref="research_runs.id"), integer("event_seq"), primary=("run_id",))
    table("research_replies", text("message_id", ref="research_messages.id"), text("session_id", ref="research_sessions.id"),
        integer("generation", default="0"), text("state", default="pending"), text("plan", optional=True),
        text("run_id", optional=True, ref="research_runs.id"), text("input_id", optional=True),
        text("result", optional=True), text("created_at"), primary=("message_id",))
    index("research_replies_pending", "research_replies", "session_id", "state")
    table("research_run_contexts", text("run_id", ref="research_runs.id"), text("checkpoint"), primary=("run_id",))
    table("research_role_models", text("session_id", ref="research_sessions.id"), text("actor"), text("config"),
        integer("revision"), text("updated_at"), primary=("session_id", "actor"))
    table("research_budget_groups", text("session_id", ref="research_sessions.id"), text("group_id"),
        integer("revision", default="1"), integer("synced_revision", default="0"), integer("remote_revision", default="0"),
        primary=("session_id",), unique=(("group_id",),))
    table("research_budget_members", text("run_id", ref="research_runs.id"), text("group_id"),
        integer("migrated", default="0"), primary=("run_id",))
    table("research_instruction_versions", text("session_id", ref="research_sessions.id"), text("target"),
        integer("revision"), text("content"), text("reason"), text("source"), text("command_id", optional=True),
        text("created_at"), sa.CheckConstraint("target IN ('core','spirit')"), sa.CheckConstraint("revision >= 0"),
        primary=("session_id", "target", "revision"))
    table("research_mode_versions", text("session_id", ref="research_sessions.id"), integer("revision"), text("mode"),
        integer("effective_from_step"), text("reason"), text("source"), text("command_id", optional=True),
        text("created_at"), primary=("session_id", "revision"))
    table("research_projects", text("id"), text("user_id"), text("workspace_id"), text("title"), text("purpose"),
        integer("revision"), text("created_at"), text("updated_at"))
    table("research_groups", text("id"), text("user_id"), text("workspace_id"), text("project_id", optional=True),
        text("title"), text("question"), text("arrangement"), integer("revision"), text("created_at"), text("updated_at"))
    table("research_group_members", text("group_id", ref="research_groups.id"),
        text("session_id", ref="research_sessions.id"), text("contribution"), primary=("group_id", "session_id"))
    index("research_groups_by_session", "research_group_members", "session_id", "group_id")
    table("research_group_versions", text("group_id", ref="research_groups.id"), integer("revision"), text("content"),
        primary=("group_id", "revision"))
    table("research_group_exchanges", text("id"), text("group_id", ref="research_groups.id"),
        text("source_message_id", ref="research_messages.id"), text("deliveries"), text("created_at"))
    table("research_group_messages", text("id"), text("group_id", ref="research_groups.id"), integer("group_revision"),
        text("text"), text("recipient", optional=True), text("deliveries"), text("created_at"),
        primary=("seq",), unique=(("id",),))
    index("research_group_message_page", "research_group_messages", "group_id", "seq")
    table("research_group_controls", text("id"), text("group_id", ref="research_groups.id"), integer("group_revision"),
        text("action"), text("instruction"), text("created_at"), primary=("seq",), unique=(("id",),))
    index("research_group_control_page", "research_group_controls", "group_id", "seq")
    table("research_group_control_deliveries", text("control_id", ref="research_group_controls.id"),
        text("session_id", ref="research_sessions.id"), text("status", default="pending"), text("error", optional=True),
        text("receipt", optional=True), primary=("control_id", "session_id"))
    index("research_group_control_pending", "research_group_control_deliveries", "status", "control_id")
    table("research_session_metadata", text("session_id", ref="research_sessions.id"), text("title"),
        text("archived_at", optional=True), integer("revision"), text("updated_at"), primary=("session_id",))
    index("research_session_metadata_archive", "research_session_metadata", "archived_at", "session_id")
    table("research_workspace_snapshots", text("step_id"), text("run_id"), text("reference"), primary=("step_id", "run_id"))
    table("research_environment_snapshots", text("step_id"), text("run_id"), text("content"), primary=("step_id", "run_id"))
    table("research_forks", text("command_id"), text("request"), text("session_id"), text("state"),
        primary=("command_id",), unique=(("session_id",),))
    table("research_inherited_context", text("session_id"), text("payload"), text("native"), primary=("session_id",))
    table("research_context_requests", text("id"), text("session_id", ref="research_sessions.id"),
        text("run_id", ref="research_runs.id"), text("submission"), integer("control_epoch"), text("state"),
        text("job", optional=True), text("resume_command", optional=True), text("error", optional=True),
        text("created_at"), text("updated_at"), primary=("seq",), unique=(("id",),))
    index("research_context_active_run", "research_context_requests", "run_id", unique=True,
          where="state IN ('pending','organizing','resume_pending')")
    table("research_memory_publications", text("step_id"), text("session_id"), text("source_cut"), primary=("step_id",))
    table("research_capture_cursors", text("name"), integer("receipt"), primary=("name",))
    table("research_history_cursors", text("session_id"), integer("ordinal"), primary=("session_id",))
    table("research_inherited_history_cursors", text("session_id"), integer("position"), primary=("session_id",))
    return metadata


def upgrade():
    bind = op.get_bind()
    metadata = schema(bind.dialect.name)
    metadata.create_all(bind, checkfirst=True)
    inspector = sa.inspect(bind)
    # Older local versions have these specific schema differences. Retain rows
    # and SQLite identity watermarks while making the declared changes.
    for name, column in (("research_sessions", sa.Column("working_directory", sa.Text, nullable=False, server_default=".")),
                         ("research_messages", sa.Column("source_run_id", sa.Text)),
                         ("research_messages", sa.Column("source_message_id", sa.Text))):
        if column.name not in {item["name"] for item in inspector.get_columns(name)}:
            op.add_column(name, column)
    if not next(item for item in inspector.get_columns("research_outbox") if item["name"] == "run_id")["nullable"]:
        with op.batch_alter_table("research_outbox") as batch:
            batch.alter_column("run_id", existing_type=sa.Text(), nullable=True)
    for table in metadata.tables.values():
        for index in table.indexes:
            index.create(bind, checkfirst=True)


def downgrade():
    raise RuntimeError("Research history is retained; destructive schema downgrade is not supported")
