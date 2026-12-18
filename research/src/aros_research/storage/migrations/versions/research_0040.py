from alembic import op
import sqlalchemy as sa

revision = "research_0040"
down_revision = "research_0039"
branch_labels = None
depends_on = None


def upgrade():
    op.drop_index("research_main_knowledge_wait", table_name="research_runs")
    pending = sa.text("consumed=0 AND status='waiting' AND kind IN ('core','dialogue','spirit')")
    op.create_index("research_main_knowledge_wait", "research_runs", ["session_id", "id"],
                    sqlite_where=pending, postgresql_where=pending)


def downgrade():
    op.drop_index("research_main_knowledge_wait", table_name="research_runs")
    pending = sa.text("consumed=0 AND status='waiting' AND kind IN ('core','dialogue')")
    op.create_index("research_main_knowledge_wait", "research_runs", ["session_id", "id"],
                    sqlite_where=pending, postgresql_where=pending)
