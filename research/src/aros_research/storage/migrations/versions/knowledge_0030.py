"""Keep import controls with their acquisition and bind its existing readers."""
from alembic import op
import sqlalchemy as sa

from aros_research.storage.sql import json_text

revision = "knowledge_0030"
down_revision = "knowledge_0029"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("knowledge_acquisitions", sa.Column("control_state", sa.Text(), nullable=False, server_default="active"))
    for table in ("knowledge_user_tasks", "knowledge_overviews"):
        op.add_column(table, sa.Column("parent_acquisition_key", sa.Text()))
        op.create_index(table + "_acquisition", table, ["parent_acquisition_key"])
    dialect = op.get_bind().dialect.name
    acquisition = json_text(dialect, "u.request_json", "acquisition_id")
    scope = " AND ".join(
        f"COALESCE(CASE WHEN {json_text(dialect, 'u.request_json', 'acquisition_scope')} IS NULL "
        f"THEN {json_text(dialect, 'u.scope_json', name)} ELSE "
        f"{json_text(dialect, 'u.request_json', 'acquisition_scope', name)} END,'')="
        f"COALESCE({json_text(dialect, 'a.scope_json', name)},'')"
        for name in ("user_id", "workspace_id", "project_id"))
    op.execute(sa.text(f"""UPDATE knowledge_user_tasks AS u SET parent_acquisition_key=(
        SELECT a.key FROM knowledge_acquisitions a WHERE
          (u.kind='organize' AND {acquisition}=a.operation_id AND {scope}) OR
          (u.kind='overview' AND u.scope_json=a.scope_json AND EXISTS(
            SELECT 1 FROM knowledge_acquisition_items i WHERE i.task_key=a.key
              AND u.operation_id=a.operation_id || :reading_suffix || CAST(i.ordinal AS TEXT)))
        LIMIT 1)""").bindparams(reading_suffix=":material-overview:"))
    scope = " AND ".join(
        f"COALESCE(CASE WHEN {json_text(dialect, 'a.interpretation_json', 'scope')} IS NULL "
        f"THEN {json_text(dialect, 'a.scope_json', name)} ELSE "
        f"{json_text(dialect, 'a.interpretation_json', 'scope', name)} END,'')="
        f"COALESCE({json_text(dialect, 'o.scope_json', name)},'')"
        for name in ("user_id", "workspace_id", "project_id"))
    op.execute(sa.text(f"""UPDATE knowledge_overviews AS o SET parent_acquisition_key=(
        SELECT a.key FROM knowledge_acquisitions a WHERE {scope} AND EXISTS(
            SELECT 1 FROM knowledge_acquisition_items i WHERE i.task_key=a.key
              AND o.operation_id=a.operation_id || :reading_suffix || CAST(i.ordinal AS TEXT))
        LIMIT 1)""").bindparams(reading_suffix=":material-overview:"))


def downgrade():
    raise NotImplementedError("Retain import controls and material-reading ownership")
