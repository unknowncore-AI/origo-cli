"""Readable retained materials and their exact Universe source versions."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0004"
down_revision = "knowledge_0003"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("knowledge_acquisitions", sa.Column("workspace_root", sa.Text()))
    op.add_column("knowledge_acquisitions", sa.Column("files_ready", sa.Integer(), nullable=False, server_default="0"))
    op.create_table("knowledge_files",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("workspace_root", sa.Text(), nullable=False),
        sa.Column("path", sa.Text(), nullable=False),
        sa.Column("path_key", sa.Text(), nullable=False, unique=True),
        sa.Column("sha256", sa.Text(), nullable=False),
        sa.Column("size_bytes", sa.BigInteger(), nullable=False),
        sa.Column("media_type", sa.Text(), nullable=False),
        sa.Column("source_sha256", sa.Text()),
        sa.Column("pending_source_sha256", sa.Text()),
        sa.Column("ready", sa.Integer(), nullable=False, server_default="0"))
    op.create_table("knowledge_file_refs",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("file_key", sa.Text(), sa.ForeignKey("knowledge_files.key"), nullable=False),
        sa.Column("ref_json", sa.Text(), nullable=False),
        sa.Column("object_json", sa.Text(), nullable=False),
        sa.Column("ready", sa.Integer(), nullable=False, server_default="0"))
    op.create_index("knowledge_file_sources", "knowledge_file_refs", ["file_key"])


def downgrade():
    raise NotImplementedError("Retain original material bindings and provenance")
