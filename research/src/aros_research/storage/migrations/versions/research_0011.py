"""Preserve the native tool source of an explicitly published conversation message."""
from alembic import op
import sqlalchemy as sa

revision = "research_0011"
down_revision = "research_0010"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("research_messages", sa.Column("source_tool_call_id", sa.Text(), nullable=True))


def downgrade():
    raise NotImplementedError("Published message sources must remain available")
