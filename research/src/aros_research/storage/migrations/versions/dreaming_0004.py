"""Requeue former native trace views without reopening Dreaming research."""
from alembic import op
import sqlalchemy as sa

from aros_research.storage.sql import json_text

revision = "dreaming_0004"
down_revision = "dreaming_0003"
branch_labels = None
depends_on = None


def upgrade():
    dialect = op.get_bind().dialect.name
    schema = json_text(dialect, "payload", "projection", "schema")
    version = json_text(dialect, "payload", "projection", "projection_version")
    run = json_text(dialect, "payload", "native_run_id")
    job = json_text(dialect, "payload", "dreaming_job_id")
    op.execute(sa.text(f"""UPDATE auxiliary_commands SET delivered=0
        WHERE operation='trace_export' AND delivered=1 AND {run} IS NOT NULL
        AND {schema}='research-native-trace-files.v1' AND COALESCE({version},'1')='1'
        AND EXISTS (SELECT 1 FROM dreaming_jobs j WHERE j.job_id={job})"""))


def downgrade():
    raise NotImplementedError("Retain admitted Dreaming trace view updates")
