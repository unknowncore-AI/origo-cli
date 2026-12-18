"""Editable knowledge files and recoverable Universe publication commands."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0015"
down_revision = "knowledge_0014"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("knowledge_document_files",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("root", sa.Text(), nullable=False),
        sa.Column("path", sa.Text(), nullable=False),
        sa.Column("file_ref_json", sa.Text()))
    op.create_table("knowledge_document_commands",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("request_json", sa.Text(), nullable=False),
        sa.Column("root", sa.Text(), nullable=False),
        sa.Column("path", sa.Text(), nullable=False),
        sa.Column("plan_json", sa.Text()),
        sa.Column("result_ref_json", sa.Text()),
        sa.Column("complete", sa.Integer(), nullable=False, server_default="0"))
    op.create_index("knowledge_document_paths", "knowledge_document_commands", ["root", "path"])


def downgrade():
    raise NotImplementedError("Retain editable knowledge and unfinished publications")
