"""Keep legacy continuation plans with their research import owner."""
from alembic import op
import sqlalchemy as sa

revision = "research_0035"
down_revision = "research_0034"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("research_legacy_imports", sa.Column("frozen", sa.Text(), nullable=True))


def downgrade():
    raise NotImplementedError("Frozen continuation plans are retained")
