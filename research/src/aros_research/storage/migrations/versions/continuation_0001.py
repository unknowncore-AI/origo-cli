"""Continuation preparation, publication and context adoption receipts."""

from alembic import op
import sqlalchemy as sa


revision = "continuation_0001"
down_revision = "auxiliary_0001"
branch_labels = None
depends_on = None


def upgrade():
    bind = op.get_bind()
    if "continuation_jobs" not in sa.inspect(bind).get_table_names():
        rowid = [sa.Column("rowid", sa.BigInteger(), sa.Identity(), unique=True)] if bind.dialect.name == "postgresql" else []
        op.create_table("continuation_jobs", sa.Column("job_id", sa.Text(), primary_key=True),
                        sa.Column("run_id", sa.Text(), nullable=False), sa.Column("request", sa.Text(), nullable=False),
                        sa.Column("status", sa.Text(), nullable=False), sa.Column("record", sa.Text(), nullable=False), *rowid)
    indexes = {item["name"] for item in sa.inspect(bind).get_indexes("continuation_jobs")}
    active = sa.text("status IN ('running','ready','publishing','applying')")
    if "continuation_active_run" not in indexes:
        op.create_index("continuation_active_run", "continuation_jobs", ["run_id"], unique=True,
                        sqlite_where=active, postgresql_where=active)
    if "continuation_pending" not in indexes:
        op.create_index("continuation_pending", "continuation_jobs", ["job_id"],
                        sqlite_where=active, postgresql_where=active)


def downgrade():
    raise NotImplementedError("Continuation history is retained; use a versioned database restore")
