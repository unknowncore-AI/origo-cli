"""Locate existing document owners by their working-file path."""
from alembic import op

revision = "knowledge_0032"
down_revision = "knowledge_0031"
branch_labels = None
depends_on = None


def upgrade():
    op.create_index("knowledge_document_file_path", "knowledge_document_files", ["root", "path"])


def downgrade():
    op.drop_index("knowledge_document_file_path", table_name="knowledge_document_files")
