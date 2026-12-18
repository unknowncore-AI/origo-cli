"""Retain collection inventory beside its existing per-member receipts."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0026"
down_revision = "knowledge_0025"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("knowledge_collection_captures", sa.Column("entry_json", sa.Text()))
    for phase, column in (("captured", "capture_json"), ("published", "record_json")):
        condition = sa.text(column + " IS NOT NULL")
        op.create_index("knowledge_collection_" + phase, "knowledge_collection_captures",
            ["task_key", "item_ordinal", "member_ordinal"],
            sqlite_where=condition, postgresql_where=condition)


def downgrade():
    raise NotImplementedError("Retain original collection inventory and member receipts")
