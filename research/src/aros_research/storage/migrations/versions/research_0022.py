"""Retain a published reply's position independently of live Run views."""
from alembic import op
import sqlalchemy as sa

revision = "research_0022"
down_revision = "research_0021"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("research_messages", sa.Column("conversation_anchor", sa.Text()))


def downgrade():
    raise NotImplementedError("Retain published conversation positions")
