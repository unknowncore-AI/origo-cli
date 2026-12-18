"""Asynchronous, versioned Step explanations in explicitly selected languages."""
from alembic import op
import sqlalchemy as sa

revision = "research_0007"
down_revision = "research_0006"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("research_step_explanation_config",
        sa.Column("session_id", sa.Text(), sa.ForeignKey("research_sessions.id"), primary_key=True),
        sa.Column("revision", sa.Integer(), nullable=False),
        sa.Column("enabled", sa.Integer(), nullable=False),
        sa.Column("updated_at", sa.Text(), nullable=False))
    op.create_table("research_step_explanation_languages",
        sa.Column("session_id", sa.Text(), sa.ForeignKey("research_step_explanation_config.session_id"), primary_key=True),
        sa.Column("language", sa.Text(), primary_key=True))
    op.create_table("research_step_explanation_sources",
        sa.Column("version", sa.Text(), primary_key=True),
        sa.Column("session_id", sa.Text(), sa.ForeignKey("research_sessions.id"), nullable=False),
        sa.Column("step_id", sa.Text(), sa.ForeignKey("research_steps.id"), nullable=False),
        sa.Column("source_run_id", sa.Text(), nullable=False),
        sa.Column("committed_at", sa.Text(), nullable=False),
        sa.Column("payload", sa.Text(), nullable=False),
        sa.Column("created_at", sa.Text(), nullable=False),
        sa.UniqueConstraint("step_id", "source_run_id", "committed_at"))
    op.create_table("research_step_explanation_jobs",
        sa.Column("id", sa.Text(), primary_key=True),
        sa.Column("session_id", sa.Text(), sa.ForeignKey("research_sessions.id"), nullable=False),
        sa.Column("step_id", sa.Text(), sa.ForeignKey("research_steps.id"), nullable=False),
        sa.Column("language", sa.Text(), nullable=False),
        sa.Column("source_version", sa.Text(), sa.ForeignKey("research_step_explanation_sources.version"), nullable=False),
        sa.Column("config_revision", sa.Integer(), nullable=False),
        sa.Column("run_id", sa.Text(), sa.ForeignKey("research_runs.id"), nullable=False, unique=True),
        sa.Column("state", sa.Text(), nullable=False),
        sa.Column("text", sa.Text(), nullable=False, server_default=""),
        sa.Column("error", sa.Text()),
        sa.Column("created_at", sa.Text(), nullable=False),
        sa.Column("finished_at", sa.Text()),
        sa.UniqueConstraint("step_id", "language", "source_version"))
    op.create_index("research_step_explanation_pending", "research_step_explanation_jobs", ["state", "created_at", "id"])
    op.create_index("research_step_explanation_session", "research_step_explanation_jobs", ["session_id", "step_id"])


def downgrade():
    raise NotImplementedError("Explanation sources, results and failed attempts are retained")
