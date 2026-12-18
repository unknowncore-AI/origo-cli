"""Retain the owned path when instruction projections move into trace."""
from alembic import op
import sqlalchemy as sa

revision = "research_0021"
down_revision = "research_0020"
branch_labels = None
depends_on = None


def upgrade():
    # NULL identifies a previously registered workspace/briefing projection.
    # Runtime relocates that exact file on use, outside the schema transaction.
    op.add_column("research_instruction_files", sa.Column("path", sa.Text()))


def downgrade():
    raise NotImplementedError("Retain the instruction projection's selected path")
