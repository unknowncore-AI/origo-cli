"""Keep delegated work and its result delivery attached to the originating Cycle."""
from alembic import op
import sqlalchemy as sa

revision = "research_0017"
down_revision = "research_0016"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("research_support_work",
        sa.Column("id", sa.Text(), primary_key=True),
        sa.Column("session_id", sa.Text(), nullable=False),
        sa.Column("cycle_id", sa.Text()),
        sa.Column("kind", sa.Text(), nullable=False),
        sa.Column("task_id", sa.Text(), nullable=False),
        sa.Column("origin_run_id", sa.Text()),
        sa.Column("tool_call_id", sa.Text()),
        sa.Column("delivery_mode", sa.Text(), nullable=False),
        sa.Column("created_at", sa.Text(), nullable=False),
        sa.UniqueConstraint("kind", "task_id"))
    op.create_index("research_support_cycle", "research_support_work", ["session_id", "cycle_id"])
    op.create_table("research_support_results",
        sa.Column("id", sa.Text(), primary_key=True),
        sa.Column("work_id", sa.Text(), nullable=False),
        sa.Column("source_version", sa.Text(), nullable=False),
        sa.Column("result", sa.Text(), nullable=False),
        sa.Column("created_at", sa.Text(), nullable=False),
        sa.Column("target_run_id", sa.Text()),
        sa.Column("message_id", sa.Text()),
        sa.Column("delivered_at", sa.Text()),
        sa.Column("observed_at", sa.Text()),
        sa.UniqueConstraint("work_id", "source_version"))
    op.create_index("research_support_result_work", "research_support_results", ["work_id", "created_at"])


def downgrade():
    raise NotImplementedError("Keep delegated work and original result delivery records")
