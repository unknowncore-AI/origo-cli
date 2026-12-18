"""Retain v08 import receipts and authenticated human message attribution."""
from alembic import op
import sqlalchemy as sa

revision = "research_0003"
down_revision = "research_0002"
branch_labels = None
depends_on = None


def upgrade():
    bind = op.get_bind()
    inspector = sa.inspect(bind)
    if "research_legacy_imports" not in inspector.get_table_names():
        op.create_table("research_legacy_imports",
            sa.Column("command_id", sa.Text(), primary_key=True),
            sa.Column("request", sa.Text(), nullable=False),
            sa.Column("session_id", sa.Text(), nullable=False, unique=True),
            sa.Column("state", sa.Text(), nullable=False))
    if "human_user_id" not in {column["name"] for column in inspector.get_columns("research_messages")}:
        op.add_column("research_messages", sa.Column("human_user_id", sa.Text()))


def downgrade():
    raise NotImplementedError("Import receipts and human provenance are retained")
