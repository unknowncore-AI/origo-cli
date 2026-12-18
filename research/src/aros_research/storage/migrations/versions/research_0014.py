"""Track Dreaming registration per immutable publication, not commit sequence."""
from alembic import op
import sqlalchemy as sa

revision = "research_0014"
down_revision = "research_0013"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("research_memory_publications",
        sa.Column("dreaming_registered", sa.Integer(), nullable=False, server_default="0"))
    op.create_index("research_memory_pending_dreaming", "research_memory_publications", ["step_id"],
        sqlite_where=sa.text("dreaming_registered=0"),
        postgresql_where=sa.text("dreaming_registered=0"))


def downgrade():
    raise NotImplementedError("Keep publication delivery receipts")
