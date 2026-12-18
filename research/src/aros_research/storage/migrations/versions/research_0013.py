"""Track the instruction revision last reflected in each editable file."""
from alembic import op
import sqlalchemy as sa

revision = "research_0013"
down_revision = "research_0012"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("research_instruction_files",
        sa.Column("session_id", sa.Text(), primary_key=True),
        sa.Column("target", sa.Text(), primary_key=True),
        sa.Column("revision", sa.Integer(), nullable=False))


def downgrade():
    raise NotImplementedError("Retain instruction file synchronization history")
