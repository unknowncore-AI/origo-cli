"""Knowledge task actors, material acquisition and real search receipts."""

from alembic import op
import sqlalchemy as sa


revision = "knowledge_0001"
down_revision = "storage_0001"
branch_labels = None
depends_on = None


def upgrade():
    bind = op.get_bind()
    existing = set(sa.inspect(bind).get_table_names())

    def order_column():
        return [sa.Column("rowid", sa.BigInteger(), sa.Identity(), unique=True)] if bind.dialect.name == "postgresql" else []

    if "knowledge_tasks" not in existing:
        op.create_table("knowledge_tasks", sa.Column("task_id", sa.Text(), primary_key=True),
            sa.Column("run_id", sa.Text(), nullable=False, unique=True),
            sa.Column("command_id", sa.Text(), nullable=False, unique=True),
            sa.Column("spec_json", sa.Text(), nullable=False),
            sa.Column("acknowledged", sa.Integer(), nullable=False, server_default="0"),
            sa.Column("outcome_json", sa.Text()), sa.Column("result_ref_json", sa.Text()),
            sa.Column("actor", sa.Text(), nullable=False, server_default="Knowledge"), *order_column())
    elif "actor" not in {column["name"] for column in sa.inspect(bind).get_columns("knowledge_tasks")}:
        op.add_column("knowledge_tasks", sa.Column("actor", sa.Text(), nullable=False, server_default="Knowledge"))
    if "knowledge_tasks_uncollected" not in {index["name"] for index in sa.inspect(bind).get_indexes("knowledge_tasks")}:
        op.create_index("knowledge_tasks_uncollected", "knowledge_tasks", ["task_id"],
                        sqlite_where=sa.text("result_ref_json IS NULL"), postgresql_where=sa.text("result_ref_json IS NULL"))
    if "knowledge_acquisitions" not in existing:
        op.create_table("knowledge_acquisitions", sa.Column("key", sa.Text(), primary_key=True),
            sa.Column("scope_json", sa.Text(), nullable=False), sa.Column("operation_id", sa.Text(), nullable=False),
            sa.Column("request_json", sa.Text(), nullable=False), sa.Column("result_json", sa.Text()), *order_column())
    if "knowledge_acquisition_items" not in existing:
        op.create_table("knowledge_acquisition_items",
            sa.Column("task_key", sa.Text(), sa.ForeignKey("knowledge_acquisitions.key"), primary_key=True),
            sa.Column("ordinal", sa.Integer(), primary_key=True),
            sa.Column("progress_json", sa.Text(), nullable=False, server_default="{}"),
            sa.Column("result_json", sa.Text()), sa.Column("done", sa.Integer(), nullable=False, server_default="0"))
    if "knowledge_source_cache" not in existing:
        op.create_table("knowledge_source_cache", sa.Column("key", sa.Text(), primary_key=True),
                        sa.Column("value_json", sa.Text(), nullable=False))
    if "knowledge_acquisition_changes" not in existing:
        op.create_table("knowledge_acquisition_changes",
            sa.Column("seq", sa.Integer().with_variant(sa.BigInteger(), "postgresql"), sa.Identity(), primary_key=True),
            sa.Column("scope_json", sa.Text(), nullable=False), sa.Column("operation_id", sa.Text(), nullable=False),
            sa.Column("ordinal", sa.Integer(), nullable=False), sa.Column("result_json", sa.Text(), nullable=False),
            sqlite_autoincrement=True)
    if "knowledge_searches" not in existing:
        op.create_table("knowledge_searches", sa.Column("key", sa.Text(), primary_key=True),
            sa.Column("operation_id", sa.Text(), nullable=False), sa.Column("scope_json", sa.Text(), nullable=False),
            sa.Column("request_json", sa.Text(), nullable=False), sa.Column("result_json", sa.Text()), *order_column())
    if "knowledge_search_attempts" not in existing:
        op.create_table("knowledge_search_attempts", sa.Column("task_key", sa.Text(), primary_key=True),
            sa.Column("provider", sa.Text(), primary_key=True), sa.Column("result_json", sa.Text(), nullable=False))
    if "knowledge_search_throttles" not in existing:
        op.create_table("knowledge_search_throttles", sa.Column("key", sa.Text(), primary_key=True),
                        sa.Column("next_at", sa.Float(), nullable=False))


def downgrade():
    raise NotImplementedError("Knowledge provenance and pending work are retained; use a versioned database restore")
