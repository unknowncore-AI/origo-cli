"""Bibliographic identity, stable citation keys and resumable library imports."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0019"
down_revision = "knowledge_0018"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("knowledge_bibliography_items",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("scope_key", sa.Text(), nullable=False),
        sa.Column("object_id", sa.Text(), nullable=False),
        sa.Column("citation_key", sa.Text(), nullable=False),
        sa.Column("ref_json", sa.Text()),
        sa.UniqueConstraint("scope_key", "citation_key", name="knowledge_bibliography_citation_key"),
        sa.UniqueConstraint("scope_key", "object_id", name="knowledge_bibliography_object"))
    op.create_table("knowledge_bibliography_identifiers",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("scope_key", sa.Text(), nullable=False),
        sa.Column("scheme", sa.Text(), nullable=False),
        sa.Column("value", sa.Text(), nullable=False),
        sa.Column("item_key", sa.Text(), nullable=False),
        sa.UniqueConstraint("scope_key", "scheme", "value", name="knowledge_bibliography_identity"))
    op.create_index("knowledge_bibliography_item_identifiers", "knowledge_bibliography_identifiers", ["item_key"])
    op.create_table("knowledge_bibliography_commands",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("request_json", sa.Text(), nullable=False),
        sa.Column("plan_json", sa.Text()),
        sa.Column("result_json", sa.Text()))
    op.create_table("knowledge_bibliography_zotero",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("scope_json", sa.Text(), nullable=False),
        sa.Column("library_json", sa.Text(), nullable=False),
        sa.Column("version", sa.BigInteger(), nullable=False, server_default="0"),
        sa.Column("next_start", sa.Integer(), nullable=False, server_default="0"),
        sa.Column("target_version", sa.BigInteger()))


def downgrade():
    raise NotImplementedError("Retain bibliography identities and unfinished imports")
