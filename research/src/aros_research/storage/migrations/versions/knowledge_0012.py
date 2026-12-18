"""Finite Knowledge task requests and source-bound completion events."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0012"
down_revision = "knowledge_0011"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("knowledge_agent_tasks",
        sa.Column("task_id", sa.Text(), primary_key=True),
        sa.Column("scope_json", sa.Text(), nullable=False),
        sa.Column("session_id", sa.Text()),
        sa.Column("current_task_id", sa.Text(), sa.ForeignKey("knowledge_tasks.task_id"), nullable=False),
        sa.Column("result_json", sa.Text()),
        sa.Column("created_at", sa.Text(), nullable=False),
        sa.Column("updated_at", sa.Text(), nullable=False))
    op.create_index("knowledge_agent_tasks_owner", "knowledge_agent_tasks", ["scope_json", "session_id"])
    op.create_table("knowledge_task_events",
        sa.Column("sequence", sa.Integer().with_variant(sa.BigInteger(), "postgresql"), sa.Identity(), primary_key=True),
        sa.Column("event_id", sa.Text(), nullable=False, unique=True),
        sa.Column("task_id", sa.Text(), sa.ForeignKey("knowledge_agent_tasks.task_id"), nullable=False),
        sa.Column("kind", sa.Text(), nullable=False),
        sa.Column("payload_json", sa.Text(), nullable=False),
        sa.Column("created_at", sa.Text(), nullable=False), sqlite_autoincrement=True)
    op.create_index("knowledge_task_events_task", "knowledge_task_events", ["task_id", "sequence"])


def downgrade():
    raise NotImplementedError("Retain Knowledge inputs, completed work and delivery sources")
