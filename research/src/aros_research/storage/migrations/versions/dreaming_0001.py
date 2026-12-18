"""Scoped Dreaming minds, source cursors and same-Run capacity recovery."""

from alembic import op
import sqlalchemy as sa


revision = "dreaming_0001"
down_revision = "continuation_0001"
branch_labels = None
depends_on = None


def upgrade():
    bind = op.get_bind()
    existing = set(sa.inspect(bind).get_table_names())

    def order_column():
        return [sa.Column("rowid", sa.BigInteger(), sa.Identity(), unique=True)] if bind.dialect.name == "postgresql" else []

    if "dreaming_topics" not in existing:
        op.create_table("dreaming_topics",
            sa.Column("scope_key", sa.Text(), primary_key=True), sa.Column("topic", sa.Text(), primary_key=True),
            sa.Column("scope", sa.Text(), nullable=False), sa.Column("object_id", sa.Text(), nullable=False, unique=True),
            sa.Column("memory", sa.Text(), nullable=False, server_default=""),
            sa.Column("memory_revision", sa.BigInteger(), nullable=False, server_default="0"),
            sa.Column("covered", sa.Text(), nullable=False, server_default="{}"),
            sa.Column("active_job", sa.Text()))
    if "dreaming_jobs" not in existing:
        op.create_table("dreaming_jobs",
            sa.Column("job_id", sa.Text(), primary_key=True), sa.Column("scope_key", sa.Text(), nullable=False),
            sa.Column("topic", sa.Text(), nullable=False), sa.Column("request", sa.Text(), nullable=False),
            sa.Column("source_cuts", sa.Text(), nullable=False), sa.Column("base_ref", sa.Text()),
            sa.Column("memory_revision", sa.BigInteger(), nullable=False), sa.Column("status", sa.Text(), nullable=False),
            sa.Column("draft", sa.Text()), sa.Column("draft_revision", sa.BigInteger(), nullable=False, server_default="0"),
            sa.Column("publication_request", sa.Text()), sa.Column("publication_ref", sa.Text()), sa.Column("error", sa.Text()),
            sa.Column("mature_refs", sa.Text(), nullable=False, server_default="[]"), *order_column())
    elif "mature_refs" not in {column["name"] for column in sa.inspect(bind).get_columns("dreaming_jobs")}:
        op.add_column("dreaming_jobs", sa.Column("mature_refs", sa.Text(), nullable=False, server_default="[]"))
    if "dreaming_drafts" not in existing:
        op.create_table("dreaming_drafts",
            sa.Column("job_id", sa.Text(), primary_key=True), sa.Column("revision", sa.BigInteger(), primary_key=True),
            sa.Column("author", sa.Text(), nullable=False), sa.Column("content", sa.Text(), nullable=False))
    if "dreaming_sources" not in existing:
        op.create_table("dreaming_sources",
            sa.Column("seq", sa.Integer().with_variant(sa.BigInteger(), "postgresql"), sa.Identity(), primary_key=True),
            sa.Column("source_key", sa.Text(), nullable=False, unique=True),
            sa.Column("user_id", sa.Text(), nullable=False), sa.Column("workspace_id", sa.Text(), nullable=False),
            sa.Column("project_id", sa.Text()), sa.Column("cut", sa.Text(), nullable=False),
            sqlite_autoincrement=True)
    if "dreaming_automatic" not in existing:
        op.create_table("dreaming_automatic",
            sa.Column("scope_key", sa.Text(), primary_key=True), sa.Column("scope", sa.Text(), nullable=False),
            sa.Column("revision", sa.BigInteger(), nullable=False), sa.Column("enabled", sa.Integer(), nullable=False),
            sa.Column("config", sa.Text(), nullable=False),
            sa.Column("source_cursor", sa.BigInteger(), nullable=False, server_default="0"),
            sa.Column("last_job", sa.Text()), *order_column())
    if "dreaming_context_recovery" not in existing:
        op.create_table("dreaming_context_recovery",
            sa.Column("job_id", sa.Text(), primary_key=True),
            sa.Column("revision", sa.BigInteger(), nullable=False, server_default="0"),
            sa.Column("record", sa.Text(), nullable=False))
    if "dreaming_context_controls" not in existing:
        op.create_table("dreaming_context_controls",
            sa.Column("seq", sa.Integer().with_variant(sa.BigInteger(), "postgresql"), sa.Identity(), primary_key=True),
            sa.Column("job_id", sa.Text(), nullable=False), sa.Column("command_id", sa.Text(), nullable=False),
            sa.Column("operation", sa.Text(), nullable=False), sa.UniqueConstraint("job_id", "command_id"),
            sqlite_autoincrement=True)

    for name, table, columns in [
        ("dreaming_sources_user", "dreaming_sources", ["user_id", "workspace_id", "seq"]),
        ("dreaming_sources_project", "dreaming_sources", ["user_id", "workspace_id", "project_id", "seq"]),
        ("dreaming_context_control_job", "dreaming_context_controls", ["job_id", "seq"]),
    ]:
        if name not in {index["name"] for index in sa.inspect(bind).get_indexes(table)}:
            op.create_index(name, table, columns)
    if "dreaming_jobs_pending" not in {index["name"] for index in sa.inspect(bind).get_indexes("dreaming_jobs")}:
        pending = sa.text("status IN ('running','ready','publishing')")
        op.create_index("dreaming_jobs_pending", "dreaming_jobs", ["job_id"],
                        sqlite_where=pending, postgresql_where=pending)


def downgrade():
    raise NotImplementedError("Dreaming provenance and pending work are retained; use a versioned database restore")
