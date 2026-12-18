"""Retain source changes for finite revisions of existing knowledge topics."""
from alembic import op
import sqlalchemy as sa


revision = "knowledge_0028"
down_revision = "knowledge_0027"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("knowledge_maintenance_scopes",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("scope_json", sa.Text(), nullable=False, unique=True),
        sa.Column("source_cursor", sa.BigInteger(), nullable=False, server_default="0"),
        sa.Column("scan_json", sa.Text()))
    op.create_table("knowledge_maintenance_topics",
        sa.Column("scope_key", sa.Text(), sa.ForeignKey("knowledge_maintenance_scopes.key"), primary_key=True),
        sa.Column("origin", sa.Text(), primary_key=True),
        sa.Column("object_id", sa.Text(), primary_key=True),
        sa.Column("source_origin", sa.Text(), primary_key=True),
        sa.Column("source_object_id", sa.Text(), primary_key=True),
        sa.Column("pending_json", sa.Text(), nullable=False),
        sa.Column("task_key", sa.Text(), sa.ForeignKey("knowledge_user_tasks.key")))
    op.create_index("knowledge_maintenance_task", "knowledge_maintenance_topics", ["task_key"])


def downgrade():
    raise NotImplementedError("Retain source changes and their existing topic revision tasks")
