"""Markdown vault membership and resumable bounded file transfers."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0018"
down_revision = "knowledge_0017"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("knowledge_vaults",
        sa.Column("vault_id", sa.Text(), primary_key=True),
        sa.Column("scope_json", sa.Text(), nullable=False),
        sa.Column("root", sa.Text(), nullable=False),
        sa.Column("path", sa.Text(), nullable=False),
        sa.Column("updated_at", sa.Text(), nullable=False),
        sa.Column("last_transfer_key", sa.Text()))
    op.create_index("knowledge_vault_paths", "knowledge_vaults", ["scope_json", "root", "path"], unique=True)
    op.create_table("knowledge_vault_members",
        sa.Column("vault_id", sa.Text(), primary_key=True),
        sa.Column("path", sa.Text(), primary_key=True),
        sa.Column("kind", sa.Text(), nullable=False),
        sa.Column("title", sa.Text(), nullable=False),
        sa.Column("ref_json", sa.Text(), nullable=False))
    op.create_table("knowledge_vault_transfers",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("command_id", sa.Text(), nullable=False),
        sa.Column("request_json", sa.Text(), nullable=False),
        sa.Column("scope_json", sa.Text(), nullable=False),
        sa.Column("vault_id", sa.Text(), nullable=False),
        sa.Column("direction", sa.Text(), nullable=False),
        sa.Column("root", sa.Text(), nullable=False),
        sa.Column("path", sa.Text(), nullable=False),
        sa.Column("phase", sa.Text(), nullable=False),
        sa.Column("total", sa.Integer(), nullable=False),
        sa.Column("updated_at", sa.Text(), nullable=False))
    op.create_table("knowledge_vault_transfer_items",
        sa.Column("transfer_key", sa.Text(), primary_key=True),
        sa.Column("ordinal", sa.Integer(), primary_key=True),
        sa.Column("path", sa.Text(), nullable=False),
        sa.Column("name", sa.Text(), nullable=False),
        sa.Column("stem", sa.Text(), nullable=False),
        sa.Column("kind", sa.Text(), nullable=False),
        sa.Column("signature_json", sa.Text()),
        sa.Column("source_ref_json", sa.Text()),
        sa.Column("result_json", sa.Text()),
        sa.Column("state", sa.Integer(), nullable=False, server_default="0"),
        sa.Column("failed", sa.Integer(), nullable=False, server_default="0"))
    op.create_index("knowledge_vault_pending", "knowledge_vault_transfer_items", ["transfer_key", "state", "ordinal"])
    op.create_index("knowledge_vault_item_paths", "knowledge_vault_transfer_items", ["transfer_key", "path"], unique=True)
    op.create_index("knowledge_vault_item_names", "knowledge_vault_transfer_items", ["transfer_key", "name"])
    op.create_index("knowledge_vault_item_stems", "knowledge_vault_transfer_items", ["transfer_key", "stem"])


def downgrade():
    raise NotImplementedError("Retain imported vault identities and unfinished transfers")
