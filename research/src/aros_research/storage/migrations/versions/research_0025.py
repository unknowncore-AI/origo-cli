"""Explicit research and delivery responsibilities for newly started Cycles."""
from alembic import op
import sqlalchemy as sa

revision = "research_0025"
down_revision = "research_0024"
branch_labels = None
depends_on = None


def upgrade():
    # Existing Cycles retain their admitted completion contract.
    op.add_column("research_cycles", sa.Column("stage", sa.Text(), nullable=True))


def downgrade():
    raise NotImplementedError("Retain the responsibility of saved research Cycles")
