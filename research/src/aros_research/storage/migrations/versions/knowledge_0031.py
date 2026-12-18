"""Find new document contributions without reading empty result histories."""
from alembic import op
import sqlalchemy as sa

from aros_research.storage.sql import json_array_length

revision = "knowledge_0031"
down_revision = "knowledge_0030"
branch_labels = None
depends_on = None


def upgrade():
    documents = json_array_length(op.get_bind().dialect.name, "payload_json", "documents")
    where = sa.text(f"kind='result' AND {documents}>0")
    op.create_index("knowledge_result_documents", "knowledge_task_events", ["task_id", "sequence"],
                    sqlite_where=where, postgresql_where=where)


def downgrade():
    op.drop_index("knowledge_result_documents", table_name="knowledge_task_events")
