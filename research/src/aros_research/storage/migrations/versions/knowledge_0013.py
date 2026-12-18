"""Keep pre-native cancellation receipts with their original submissions."""
from alembic import op
import sqlalchemy as sa

from aros_research.storage.sql import json_bool, json_text

revision = "knowledge_0013"
down_revision = "knowledge_0012"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("knowledge_tasks", sa.Column("cancellation_json", sa.Text()))
    dialect = op.get_bind().dialect.name
    # One-time adoption includes receipts whose logical owner already continued.
    uncreated = json_bool(dialect, "e.payload_json", "native_created")
    planned = json_text(dialect, "e.payload_json", "planned_run_id")
    op.execute(sa.text(f"""UPDATE knowledge_tasks SET cancellation_json=e.payload_json
        FROM knowledge_task_events e WHERE e.kind='result' AND {uncreated} IS FALSE
        AND knowledge_tasks.run_id={planned}"""))
    uncreated = json_bool(dialect, "a.result_json", "native_created")
    op.execute(sa.text(f"""UPDATE knowledge_tasks SET cancellation_json=a.result_json
        FROM knowledge_agent_tasks a WHERE knowledge_tasks.task_id=a.current_task_id
        AND knowledge_tasks.cancellation_json IS NULL AND {uncreated} IS FALSE"""))
    op.drop_index("knowledge_tasks_uncollected", table_name="knowledge_tasks")
    pending = sa.text("result_ref_json IS NULL AND cancellation_json IS NULL")
    op.create_index("knowledge_tasks_uncollected", "knowledge_tasks", ["task_id"],
                    sqlite_where=pending, postgresql_where=pending)


def downgrade():
    raise NotImplementedError("Retain cancellation receipts and prepared task history")
