"""Retain deletion progress independently of the records being removed."""
from alembic import op
import sqlalchemy as sa

revision = "research_0020"
down_revision = "research_0019"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("research_purges",
        sa.Column("command_id", sa.Text(), primary_key=True),
        sa.Column("kind", sa.Text(), nullable=False),
        sa.Column("id", sa.Text(), nullable=False),
        sa.Column("revision", sa.Integer(), nullable=False),
        sa.Column("scope", sa.Text(), nullable=False),
        sa.Column("plan", sa.Text()),
        sa.Column("progress", sa.Text(), nullable=False, server_default="{}"),
        sa.Column("status", sa.Text(), nullable=False, server_default="pending"),
        sa.Column("error", sa.Text()),
        sa.Column("created_at", sa.Text(), nullable=False),
        sa.Column("completed_at", sa.Text()),
        sa.UniqueConstraint("kind", "id"))
    op.create_table("research_purge_sessions",
        sa.Column("session_id", sa.Text(), primary_key=True),
        sa.Column("command_id", sa.Text(), sa.ForeignKey("research_purges.command_id"), nullable=False))
    op.create_index("research_purge_pending", "research_purges", ["status", "created_at"])


def downgrade():
    raise NotImplementedError("Keep accepted permanent deletion receipts")
