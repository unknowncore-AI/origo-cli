"""Retain actual material reading and explicitly reported use by exact version."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0011"
down_revision = "knowledge_0010"
branch_labels = None
depends_on = None


def upgrade():
    order = ([sa.Column("rowid", sa.BigInteger(), sa.Identity(), unique=True)]
             if op.get_bind().dialect.name == "postgresql" else [])
    op.create_table("knowledge_activity",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("tenant_key", sa.Text(), nullable=False),
        sa.Column("scope_json", sa.Text(), nullable=False),
        sa.Column("source_scope_json", sa.Text(), nullable=False),
        sa.Column("material_scope_json", sa.Text(), nullable=False),
        sa.Column("material_key", sa.Text(), nullable=False),
        sa.Column("source_key", sa.Text(), nullable=False),
        sa.Column("episode_key", sa.Text(), nullable=False),
        sa.Column("action", sa.Text(), nullable=False),
        sa.Column("reader_key", sa.Text(), nullable=False),
        sa.Column("session_id", sa.Text()),
        sa.Column("event_json", sa.Text(), nullable=False),
        sa.Column("recorded_at", sa.BigInteger(), nullable=False), *order)
    op.create_index("knowledge_activity_material", "knowledge_activity", ["tenant_key", "material_key"])
    op.create_index("knowledge_activity_source", "knowledge_activity", ["tenant_key", "source_key"])


def downgrade():
    raise NotImplementedError("Retain material reading and use history")
