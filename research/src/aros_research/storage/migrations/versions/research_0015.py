"""Persist Session working-context choices independently of model capacities."""
from alembic import op
import sqlalchemy as sa

revision = "research_0015"
down_revision = "research_0014"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("research_context_policies",
        sa.Column("session_id", sa.Text(), sa.ForeignKey("research_sessions.id"), primary_key=True),
        sa.Column("policy", sa.Text(), nullable=False),
        sa.Column("revision", sa.Integer(), nullable=False))


def downgrade():
    raise NotImplementedError("Keep human context choices and their revisions")
