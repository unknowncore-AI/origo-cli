"""Project native tool counts alongside the existing event consumption cursor."""
from alembic import op
import sqlalchemy as sa

revision = "research_0027"
down_revision = "research_0026"
branch_labels = None
depends_on = None


def upgrade():
    # Old cursors have not counted their historical tool calls. NULL preserves
    # that distinction until the existing native event stream is observed.
    op.add_column("research_run_cursors", sa.Column("tool_count", sa.BigInteger(), nullable=True))
    op.add_column("research_run_cursors", sa.Column("tool_event_seq", sa.BigInteger(), nullable=True))


def downgrade():
    raise NotImplementedError("Retain native work observations")
