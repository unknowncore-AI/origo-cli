"""Queue existing user-level Knowledge transcripts through the file outbox."""
import json

from alembic import op
import sqlalchemy as sa

from aros_research.storage.sql import json_text

revision = "knowledge_0014"
down_revision = "knowledge_0013"
branch_labels = None
depends_on = None


def upgrade():
    from aros_research.knowledge.trace import payload
    from aros_research.knowledge.tasks import KnowledgeTasks
    from aros_research.knowledge._storage import encoded

    bind = op.get_bind()
    session = json_text(bind.dialect.name, "spec_json", "domain", "session_id")
    rows = bind.execute(sa.text(f"""SELECT rowid AS position,task_id,run_id,actor,outcome_json
        FROM knowledge_tasks WHERE acknowledged=1 AND cancellation_json IS NULL
        AND {session} IS NULL ORDER BY rowid""")).mappings()
    for row in rows:
        snapshot = json.loads(row["outcome_json"]) if row["outcome_json"] else {}
        bind.execute(sa.text("""INSERT INTO auxiliary_commands(command_id,owner,branch_id,operation,payload)
            VALUES(:id,:owner,:branch,'trace_export',:payload) ON CONFLICT(command_id) DO NOTHING"""),
            {"id": f"knowledge-trace:{row['position']}", "owner": KnowledgeTasks._owner(row["task_id"]),
             "branch": row["task_id"], "payload": encoded({**payload(row, through_event=snapshot.get("last_event_seq")),
                                                            "contexts_pending": True})})


def downgrade():
    raise NotImplementedError("Retain Knowledge research history and pending file delivery")
