"""TTCS requests, integration, human inputs and result receipts."""

from alembic import op
import sqlalchemy as sa


revision = "ttcs_0001"
down_revision = "auxiliary_0001"
branch_labels = None
depends_on = None


def upgrade():
    bind = op.get_bind()
    existing = set(sa.inspect(bind).get_table_names())
    if "ttcs_tasks" not in existing:
        rowid = [sa.Column("rowid", sa.BigInteger(), sa.Identity(), unique=True)] if bind.dialect.name == "postgresql" else []
        op.create_table("ttcs_tasks", sa.Column("task_id", sa.Text(), primary_key=True),
                        sa.Column("request", sa.Text(), nullable=False), *rowid)
    if "ttcs_collections" not in existing:
        op.create_table("ttcs_collections", sa.Column("task_id", sa.Text(), primary_key=True),
                        sa.Column("consumer_id", sa.Text(), primary_key=True),
                        sa.Column("result_hash", sa.Text(), primary_key=True),
                        sa.Column("receipt", sa.Text(), nullable=False))
    if "ttcs_integrations" not in existing:
        op.create_table("ttcs_integrations", sa.Column("task_id", sa.Text(), primary_key=True),
                        sa.Column("config", sa.Text(), nullable=False),
                        sa.Column("state", sa.Text(), nullable=False, server_default="pending"),
                        sa.Column("control", sa.Text(), nullable=False, server_default="resume"))
    if "ttcs_controls" not in existing:
        op.create_table("ttcs_controls", sa.Column("task_id", sa.Text(), primary_key=True),
                        sa.Column("command_id", sa.Text(), primary_key=True),
                        sa.Column("operation", sa.Text(), nullable=False))
    if "ttcs_inputs" not in existing:
        op.create_table("ttcs_inputs",
                        sa.Column("seq", sa.Integer().with_variant(sa.BigInteger(), "postgresql"), sa.Identity(), primary_key=True),
                        sa.Column("task_id", sa.Text(), nullable=False),
                        sa.Column("command_id", sa.Text(), nullable=False),
                        sa.Column("message", sa.Text(), nullable=False),
                        sa.Column("branch_id", sa.Text()), sa.UniqueConstraint("task_id", "command_id"),
                        sqlite_autoincrement=True)


def downgrade():
    raise NotImplementedError("TTCS history is retained; use a versioned database restore")
