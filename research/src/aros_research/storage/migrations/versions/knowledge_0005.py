"""Exact Session source continuity, derived from existing native/Knowledge receipts."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0005"
down_revision = "knowledge_0004"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("knowledge_session_sources",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("ref_json", sa.Text(), nullable=False),
        sa.Column("scope_json", sa.Text(), nullable=False),
        sa.Column("source_json", sa.Text(), nullable=False))
    op.create_table("knowledge_session_source_runs",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("revision", sa.Integer(), nullable=False),
        sa.Column("acquisitions_json", sa.Text(), nullable=False))


def downgrade():
    raise NotImplementedError("Retain exact source provenance and recovery cursors")
