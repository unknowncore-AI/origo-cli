"""Index unresolved document links without copying document content."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0034"
down_revision = "knowledge_0033"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("knowledge_document_link_sources",
        sa.Column("key", sa.Text(), sa.ForeignKey("knowledge_document_files.key", ondelete="CASCADE"), primary_key=True),
        sa.Column("indexed_ref_json", sa.Text(), nullable=False),
        sa.Column("symbols_json", sa.Text(), nullable=False),
        sa.Column("generation", sa.BigInteger(), nullable=False),
        sa.Column("checked_generation", sa.BigInteger(), nullable=False),
        sa.Column("command_key", sa.Text()))
    pending = sa.text("generation>checked_generation OR command_key IS NOT NULL")
    op.create_index("knowledge_document_link_pending", "knowledge_document_link_sources", ["key"],
                    sqlite_where=pending, postgresql_where=pending)
    op.create_table("knowledge_document_unresolved_links",
        sa.Column("source_key", sa.Text(), sa.ForeignKey("knowledge_document_link_sources.key", ondelete="CASCADE"), primary_key=True),
        sa.Column("root", sa.Text(), nullable=False),
        sa.Column("lookup_kind", sa.Text(), primary_key=True),
        sa.Column("lookup_key", sa.Text(), primary_key=True))
    op.create_index("knowledge_document_link_targets", "knowledge_document_unresolved_links",
                    ["root", "lookup_kind", "lookup_key", "source_key"])


def downgrade():
    op.drop_table("knowledge_document_unresolved_links")
    op.drop_table("knowledge_document_link_sources")
