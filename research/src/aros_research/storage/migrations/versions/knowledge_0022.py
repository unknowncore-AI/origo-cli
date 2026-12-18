"""Capture directory members without rewriting the whole inventory per file."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0022"
down_revision = "knowledge_0021"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("knowledge_collection_captures",
        sa.Column("task_key", sa.Text(), primary_key=True),
        sa.Column("item_ordinal", sa.Integer(), primary_key=True),
        sa.Column("member_ordinal", sa.Integer(), primary_key=True),
        sa.Column("capture_json", sa.Text()),
        sa.Column("record_json", sa.Text()),
        sa.ForeignKeyConstraint(["task_key", "item_ordinal"],
                                ["knowledge_acquisition_items.task_key", "knowledge_acquisition_items.ordinal"]))


def downgrade():
    raise NotImplementedError("Retain directory capture and publication receipts")
