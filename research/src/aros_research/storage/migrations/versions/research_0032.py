"""Refresh completed native trace views through their existing export owner."""
from alembic import op
import sqlalchemy as sa

from aros_research.storage.sql import json_text

revision = "research_0032"
down_revision = "research_0031"
branch_labels = None
depends_on = None


def upgrade():
    dialect = op.get_bind().dialect.name
    schema = json_text(dialect, "payload", "projection", "schema")
    version = json_text(dialect, "payload", "projection", "projection_version")
    run = json_text(dialect, "payload", "native_run_id")
    # Pending deliveries already use the new projector. Reopen only the former
    # completed views; their payloads, directories and native Runs stay intact.
    op.execute(sa.text(f"""UPDATE research_outbox SET state='pending',error=NULL
        WHERE operation='trace_export' AND state='done' AND {run} IS NOT NULL
        AND {schema}='research-native-trace-files.v1' AND COALESCE({version},'1')='1'
        AND NOT EXISTS (SELECT 1 FROM research_purge_sessions p
                        WHERE p.session_id=research_outbox.session_id)"""))


def downgrade():
    raise NotImplementedError("Retain admitted trace view updates")
