"""Stable semantic search pages and explicit text-fragment locations."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0020"
down_revision = "knowledge_0019"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("knowledge_semantic_fragments", sa.Column("field", sa.Text(), nullable=False, server_default="body"))
    op.add_column("knowledge_semantic_fragments", sa.Column("byte_start", sa.Integer(), nullable=False, server_default="0"))
    op.add_column("knowledge_semantic_fragments", sa.Column("byte_end", sa.Integer(), nullable=False, server_default="0"))
    op.create_table("knowledge_discovery_pages",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("scope_json", sa.Text(), nullable=False),
        sa.Column("request_json", sa.Text(), nullable=False),
        sa.Column("selection_json", sa.Text(), nullable=False),
        sa.Column("created_at", sa.BigInteger(), nullable=False))
    op.create_index("knowledge_discovery_expiry", "knowledge_discovery_pages", ["created_at"])


def downgrade():
    raise NotImplementedError("Retain saved source selections and fragment locations")
