"""Persistent Main conversation conditions, independent of Run execution."""
from alembic import op
import sqlalchemy as sa

revision = "research_0008"
down_revision = "research_0007"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("research_waits",
        sa.Column("id", sa.Text(), primary_key=True),
        sa.Column("session_id", sa.Text(), sa.ForeignKey("research_sessions.id"), nullable=False),
        sa.Column("run_id", sa.Text(), sa.ForeignKey("research_runs.id"), nullable=False),
        sa.Column("tool_call_id", sa.Text(), nullable=False),
        sa.Column("condition", sa.Text(), nullable=False),
        sa.Column("human_seq", sa.Integer(), nullable=False),
        sa.Column("initial_cycle_status", sa.Text(), nullable=False),
        sa.Column("status", sa.Text(), nullable=False),
        sa.Column("result", sa.Text()),
        sa.Column("created_at", sa.Text(), nullable=False),
        sa.Column("resolved_at", sa.Text()),
        sa.UniqueConstraint("run_id", "tool_call_id"))
    op.create_index("research_waits_run", "research_waits", ["run_id", "status"])


def downgrade():
    raise NotImplementedError("Pending conversation conditions are retained")
