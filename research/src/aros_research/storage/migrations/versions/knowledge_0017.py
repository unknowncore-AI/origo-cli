"""Rebuildable semantic indexes over exact Universe content versions."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0017"
down_revision = "knowledge_0016"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("knowledge_embedding_configuration",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("scope_json", sa.Text(), nullable=False),
        sa.Column("revision", sa.Integer(), nullable=False),
        sa.Column("configuration_json", sa.Text(), nullable=False),
        sa.Column("updated_at", sa.Text(), nullable=False))
    op.create_table("knowledge_embedding_commands",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("request_json", sa.Text(), nullable=False),
        sa.Column("result_json", sa.Text(), nullable=False))
    op.create_table("knowledge_semantic_indexes",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("owner_key", sa.Text(), nullable=False),
        sa.Column("scope_json", sa.Text(), nullable=False),
        sa.Column("configuration_json", sa.Text(), nullable=False),
        sa.Column("source_cursor", sa.BigInteger(), nullable=False, server_default="0"),
        sa.Column("working_json", sa.Text()),
        sa.Column("error_json", sa.Text()),
        sa.Column("updated_at", sa.Text(), nullable=False))
    op.create_index("knowledge_semantic_owners", "knowledge_semantic_indexes", ["owner_key", "key"])
    op.create_table("knowledge_semantic_shards",
        sa.Column("index_key", sa.Text(), primary_key=True),
        sa.Column("ordinal", sa.Integer(), primary_key=True),
        sa.Column("path", sa.Text(), nullable=False),
        sa.Column("count", sa.Integer(), nullable=False),
        sa.Column("dimensions", sa.Integer(), nullable=False))
    op.create_table("knowledge_semantic_fragments",
        sa.Column("id", sa.Integer(), primary_key=True, autoincrement=True),
        sa.Column("key", sa.Text(), nullable=False, unique=True),
        sa.Column("index_key", sa.Text(), nullable=False),
        sa.Column("shard", sa.Integer(), nullable=False),
        sa.Column("ref_json", sa.Text(), nullable=False),
        sa.Column("object_ref_json", sa.Text(), nullable=False),
        sa.Column("start", sa.Integer(), nullable=False),
        sa.Column("end", sa.Integer(), nullable=False))
    op.create_index("knowledge_semantic_fragments_shard", "knowledge_semantic_fragments", ["index_key", "shard", "id"])


def downgrade():
    raise NotImplementedError("Retain semantic configuration and incremental indexing progress")
