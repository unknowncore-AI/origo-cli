"""Retain exact Knowledge sources on their original human message."""
from alembic import op
import sqlalchemy as sa

revision = "research_0016"
down_revision = "research_0015"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("research_messages", sa.Column("sources", sa.Text(), nullable=False, server_default="[]"))


def downgrade():
    raise NotImplementedError("Keep human source references and their original message identity")
