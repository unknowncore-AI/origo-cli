"""Seek pending Main dependencies without walking completed research Runs."""
from alembic import op
import sqlalchemy as sa

revision = "research_0034"
down_revision = "research_0033"
branch_labels = None
depends_on = None


def upgrade():
    pending = sa.text("consumed=0 AND status='waiting' AND kind IN ('core','dialogue')")
    op.create_index("research_main_knowledge_wait", "research_runs", ["session_id", "id"],
                    sqlite_where=pending, postgresql_where=pending)


def downgrade():
    op.drop_index("research_main_knowledge_wait", table_name="research_runs")
