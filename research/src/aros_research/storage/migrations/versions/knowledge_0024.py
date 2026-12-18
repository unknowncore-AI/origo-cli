"""Find unfinished material items without scanning completed source receipts."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0024"
down_revision = "knowledge_0023"
branch_labels = None
depends_on = None


def upgrade():
    op.create_index("knowledge_acquisition_unfinished", "knowledge_acquisition_items", ["task_key", "ordinal"],
                    sqlite_where=sa.text("done=0"), postgresql_where=sa.text("done=0"))


def downgrade():
    op.drop_index("knowledge_acquisition_unfinished", "knowledge_acquisition_items")
