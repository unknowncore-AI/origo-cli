"""Versioned SessionSpirit working memory with immutable source cuts."""
from alembic import op
import sqlalchemy as sa

revision = "research_0006"
down_revision = "research_0005"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("research_spirit_memory_config",
        sa.Column("session_id", sa.Text(), sa.ForeignKey("research_sessions.id"), primary_key=True),
        sa.Column("revision", sa.Integer(), nullable=False),
        sa.Column("memory_target_tokens", sa.Integer(), nullable=False),
        sa.Column("updated_at", sa.Text(), nullable=False))
    op.add_column("research_spirit_memory", sa.Column("through_event", sa.BigInteger()))
    op.add_column("research_spirit_memory", sa.Column("source_cut", sa.Text()))
    op.add_column("research_spirit_memory", sa.Column("job_id", sa.Text()))
    op.create_index("research_spirit_memory_job", "research_spirit_memory", ["job_id"], unique=True)
    op.create_table("research_spirit_memory_jobs",
        sa.Column("id", sa.Text(), primary_key=True),
        sa.Column("session_id", sa.Text(), sa.ForeignKey("research_sessions.id"), nullable=False),
        sa.Column("base_revision", sa.Integer(), nullable=False),
        sa.Column("after_event", sa.BigInteger(), nullable=False),
        sa.Column("through_event", sa.BigInteger(), nullable=False),
        sa.Column("request", sa.Text(), nullable=False),
        sa.Column("run_id", sa.Text(), sa.ForeignKey("research_runs.id"), nullable=False, unique=True),
        sa.Column("state", sa.Text(), nullable=False),
        sa.Column("error", sa.Text()),
        sa.Column("published_revision", sa.Integer()),
        sa.Column("created_at", sa.Text(), nullable=False))
    op.create_index("research_spirit_memory_pending", "research_spirit_memory_jobs", ["state", "session_id"])


def downgrade():
    raise NotImplementedError("Published memory and its source cuts are retained")
