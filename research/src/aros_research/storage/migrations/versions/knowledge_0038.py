from alembic import op

revision = "knowledge_0038"
down_revision = "knowledge_0037"
branch_labels = None
depends_on = None


def upgrade():
    op.create_index("knowledge_user_operation_scope", "knowledge_user_tasks", ["operation_id", "scope_json"])


def downgrade():
    op.drop_index("knowledge_user_operation_scope", table_name="knowledge_user_tasks")
