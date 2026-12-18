"""Observe active organization owners without walking every material reader."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0033"
down_revision = "knowledge_0032"
branch_labels = None
depends_on = None


def upgrade():
    where = sa.text("kind='organize'")
    op.create_index("knowledge_user_organization_scope", "knowledge_user_tasks", ["scope_json", "key"],
                    sqlite_where=where, postgresql_where=where)
    where = sa.text("child_task_id IS NOT NULL AND contribution_json IS NULL")
    op.create_index("knowledge_organization_uncollected", "knowledge_organization_items", ["task_key", "child_task_id"],
                    sqlite_where=where, postgresql_where=where)


def downgrade():
    op.drop_index("knowledge_organization_uncollected", table_name="knowledge_organization_items")
    op.drop_index("knowledge_user_organization_scope", table_name="knowledge_user_tasks")
