"""Indexes for bounded pending-work pages and existing owner lookups."""
from alembic import op
import sqlalchemy as sa

from aros_research.storage.sql import json_bool, json_text

revision = "knowledge_0025"
down_revision = "knowledge_0024"
branch_labels = None
depends_on = None


def upgrade():
    dialect = op.get_bind().dialect.name

    def index(name, table, fields, where):
        op.create_index(name, table, fields, sqlite_where=sa.text(where), postgresql_where=sa.text(where))

    uncreated = json_bool(dialect, "result_json", "native_created")
    receipt = json_text(dialect, "result_json", "result_ref")
    logical = f"result_json IS NULL OR ({uncreated} IS FALSE AND {receipt} IS NULL)"
    index("knowledge_agent_pending_scope", "knowledge_agent_tasks", ["scope_json", "task_id"], logical)
    index("knowledge_agent_pending_native", "knowledge_agent_tasks", ["current_task_id"], logical)
    index("knowledge_native_pending_scope", "knowledge_tasks",
          [sa.text("(" + json_text(dialect, "spec_json", "scope") + ")"), "task_id"],
          "result_ref_json IS NULL AND cancellation_json IS NULL")
    index("knowledge_user_pending_scope", "knowledge_user_tasks", ["scope_json", "key"],
          "status IN ('pending','running','waiting','awaiting_model')")
    for name, table in (("overview", "knowledge_overviews"), ("synthesis", "knowledge_syntheses")):
        index("knowledge_" + name + "_pending_scope", table, ["scope_json", "key"],
              "status IN ('pending','running','waiting','paused')")
    index("knowledge_search_pending_scope", "knowledge_searches", ["scope_json", "key"], "result_json IS NULL")
    index("knowledge_semantic_pending_scope", "knowledge_embedding_configuration", ["scope_json", "key"],
          "configuration_json<>'null'")
    index("knowledge_acquisition_pending_scope", "knowledge_acquisitions",
          ["scope_json", "rowid"] if dialect == "postgresql" else ["scope_json"],
          "result_json IS NULL OR interpretation_ready=0")
    index("knowledge_acquisition_parser_pending", "knowledge_acquisition_items", ["task_key", "ordinal"],
          "done=0 AND " + json_text(dialect, "progress_json", "parser_execution") + " IS NOT NULL")
    index("knowledge_trace_pending", "auxiliary_commands", ["command_id"], "operation='trace_export' AND delivered=0")
    index("knowledge_reading_native", "knowledge_overview_stages", ["run_task_id"],
          "run_task_id IS NOT NULL AND output_json IS NULL AND error_json IS NULL")
    index("knowledge_organization_native", "knowledge_organization_items", ["child_task_id", "task_key"],
          "child_task_id IS NOT NULL")
    op.create_index("knowledge_configuration_owner", "knowledge_user_config",
        [sa.text("(" + json_text(dialect, "scope_json", name) + ")") for name in ("user_id", "workspace_id")])


def downgrade():
    for name, table in (
        ("knowledge_agent_pending_scope", "knowledge_agent_tasks"),
        ("knowledge_agent_pending_native", "knowledge_agent_tasks"),
        ("knowledge_native_pending_scope", "knowledge_tasks"),
        ("knowledge_user_pending_scope", "knowledge_user_tasks"),
        ("knowledge_overview_pending_scope", "knowledge_overviews"),
        ("knowledge_synthesis_pending_scope", "knowledge_syntheses"),
        ("knowledge_search_pending_scope", "knowledge_searches"),
        ("knowledge_semantic_pending_scope", "knowledge_embedding_configuration"),
        ("knowledge_acquisition_pending_scope", "knowledge_acquisitions"),
        ("knowledge_acquisition_parser_pending", "knowledge_acquisition_items"),
        ("knowledge_trace_pending", "auxiliary_commands"),
        ("knowledge_reading_native", "knowledge_overview_stages"),
        ("knowledge_organization_native", "knowledge_organization_items"),
        ("knowledge_configuration_owner", "knowledge_user_config"),
    ):
        op.drop_index(name, table_name=table)
