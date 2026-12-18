"""Admit one background trace migration for retained Session history."""
from datetime import datetime, timezone
import json

from alembic import op
import sqlalchemy as sa

revision = "research_0031"
down_revision = "research_0030"
branch_labels = None
depends_on = None


def upgrade():
    connection = op.get_bind()
    sessions = connection.execute(sa.text("""SELECT s.id FROM research_sessions s
        WHERE NOT EXISTS (SELECT 1 FROM research_purge_sessions p WHERE p.session_id=s.id)
        AND (EXISTS (SELECT 1 FROM research_runs r WHERE r.session_id=s.id AND r.snapshot IS NOT NULL)
          OR EXISTS (SELECT 1 FROM research_observer_runs r WHERE r.session_id=s.id
                     AND r.snapshot IS NOT NULL AND r.status!='pending_create')
          OR EXISTS (SELECT 1 FROM research_outbox o WHERE o.session_id=s.id AND o.operation='trace_export'))
        ORDER BY s.id"""))
    created = datetime.now(timezone.utc).isoformat()
    for session_id, in sessions:
        # The existing trace owner performs file I/O after startup. Neither
        # snapshots nor research control state are rewritten by this migration.
        connection.execute(sa.text("""INSERT INTO research_outbox
            (command_id,session_id,run_id,operation,payload,created_at)
            VALUES (:command,:session,NULL,'trace_export',:payload,:created)
            ON CONFLICT(command_id) DO NOTHING"""), {
                "command": f"trace-history:{session_id}:{revision}", "session": session_id,
                "payload": json.dumps({"native_history": revision, "target_session_id": session_id},
                                      ensure_ascii=False, sort_keys=True, separators=(",", ":")),
                "created": created,
            })


def downgrade():
    raise NotImplementedError("Retain admitted trace history work")
