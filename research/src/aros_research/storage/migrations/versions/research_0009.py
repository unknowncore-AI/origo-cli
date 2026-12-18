"""Durable short Session ID allocation, including ordinals beyond ZZ."""
from alembic import op
import sqlalchemy as sa

revision = "research_0009"
down_revision = "research_0008"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("research_session_sequences",
        sa.Column("day", sa.Text(), primary_key=True),
        sa.Column("next_ordinal", sa.Text(), nullable=False))


def downgrade():
    raise NotImplementedError("Issued Session ordinals must not be reused")
