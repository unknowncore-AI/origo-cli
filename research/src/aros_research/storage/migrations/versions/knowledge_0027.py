"""Freeze bibliography import records and retain their original item receipts."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0027"
down_revision = "knowledge_0026"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("knowledge_bibliography_import_items",
        sa.Column("command_key", sa.Text(), primary_key=True),
        sa.Column("ordinal", sa.BigInteger(), primary_key=True),
        sa.Column("record_json", sa.Text(), nullable=False),
        sa.Column("child_command_key", sa.Text()),
        sa.Column("error_json", sa.Text()))
    pending = sa.text("child_command_key IS NULL AND error_json IS NULL")
    op.create_index("knowledge_bibliography_import_pending", "knowledge_bibliography_import_items",
        ["command_key", "ordinal"], sqlite_where=pending, postgresql_where=pending)


def downgrade():
    raise NotImplementedError("Retain bibliography import inputs and published item receipts")
