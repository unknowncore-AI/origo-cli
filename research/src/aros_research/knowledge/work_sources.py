"""Read pending identities and their existing advancing owners in bounded pages."""
from dataclasses import dataclass

from ..storage.sql import json_bool, json_text
from .control_state import pending_control_sql, reading_state_sql, user_state_sql


def logical_pending(dialect, alias="t"):
    uncreated = json_bool(dialect, alias + ".result_json", "native_created")
    receipt = json_text(dialect, alias + ".result_json", "result_ref")
    return f"({alias}.result_json IS NULL OR ({uncreated} IS FALSE AND {receipt} IS NULL))"


def user_pending(dialect, alias="t"):
    owner = " AND ".join(f"{json_text(dialect, 'c.scope_json', name)}="
                         f"{json_text(dialect, alias + '.scope_json', name)}"
                         for name in ("user_id", "workspace_id"))
    model = json_text(dialect, "c.config_json", "model")
    return f"""(({user_state_sql(alias)}='active' AND ({alias}.status IN ('pending','running','waiting') OR
        ({alias}.status='awaiting_model' AND EXISTS(SELECT 1 FROM knowledge_user_config c
            WHERE {owner} AND {model} IS NOT NULL)))) OR
        {pending_control_sql("'knowledge-user-task:' || " + alias + '.key')})"""


@dataclass(frozen=True)
class PendingSource:
    name: str
    kind: str
    table: str
    cursor: str
    ident: str
    scope: str | None
    pending: str
    eligible: str = "TRUE"
    fields: str = ""
    scope_lookup: str | None = None
    sequence: tuple[str, str] | None = None
    one_per_scope: bool = False
    inflight: str | None = None

    def select(self, *, where="", suffix=""):
        columns = f"{self.cursor} AS cursor,{self.ident} AS id"
        if self.scope:
            columns += f",{self.scope} AS scope_json"
        if self.fields:
            columns += "," + self.fields
        return f"SELECT {columns} FROM {self.table} WHERE {self.pending}{where}{suffix}"

    def project(self, query):
        scope = f",{self.scope_lookup} AS scope_json" if self.scope_lookup else ""
        return f"SELECT p.*{scope},({self.eligible}) AS eligible FROM ({query}) p"


def sources(dialect):
    # Select actual control owners so the OR can use both existing task indexes.
    controls = """t.key IN (SELECT substr(c.owner,length('knowledge-user-task:')+1)
        FROM auxiliary_commands c WHERE c.delivered=0 AND c.operation='work_control'
          AND substr(c.owner,1,length('knowledge-user-task:'))='knowledge-user-task:')"""
    user_work = ("(t.status IN ('pending','running','waiting','awaiting_model') OR " +
                 controls + ")")
    organizing = "t.kind='organize'"
    admitted = "t.spec_json IS NOT NULL OR " + controls
    inflight = f"""t.kind<>'organize' AND t.spec_json IS NOT NULL
        AND t.status IN ('pending','running') AND {user_state_sql('t')}='active'"""
    managed = f"""EXISTS(SELECT 1 FROM knowledge_user_tasks u
        WHERE SUBSTR(p.id,1,LENGTH('user-knowledge:'))='user-knowledge:'
          AND u.key=SUBSTR(p.id,LENGTH('user-knowledge:')+1) AND u.scope_json=p.scope_json
          AND ({user_pending(dialect, 'u')} OR {user_state_sql()} IN ('paused','cancelled')))"""
    failed = json_text(dialect, "m.contribution_json", "status")
    failed_run = json_text(dialect, "m.contribution_json", "run_id")
    organization = f"""EXISTS(SELECT 1 FROM knowledge_organization_items m
        JOIN knowledge_user_tasks u ON u.key=m.task_key WHERE m.child_task_id=p.id AND (
            (u.status IN ('pending','running','waiting') AND m.contribution_json IS NULL)
            OR {user_state_sql()} IN ('paused','cancelled')
            OR ({failed}='failed' AND {failed_run}=p.run_id)))"""
    reading = """EXISTS(SELECT 1 FROM knowledge_overview_stages s
        JOIN knowledge_overviews o ON o.key=s.task_key WHERE s.run_task_id=p.id
          AND o.status IN ('pending','running','waiting','paused')
          AND s.output_json IS NULL AND s.error_json IS NULL)"""
    logical = f"""EXISTS(SELECT 1 FROM knowledge_agent_tasks t
        WHERE t.current_task_id=p.id AND {logical_pending(dialect)})"""
    trace_scope = f"""(SELECT {json_text(dialect, 'n.spec_json', 'scope')}
        FROM knowledge_tasks n WHERE n.task_id=p.task_id)"""
    return (
        PendingSource("logical", "knowledge", "knowledge_agent_tasks t JOIN knowledge_tasks n ON n.task_id=t.current_task_id",
            "t.task_id", "t.task_id", "t.scope_json", logical_pending(dialect),
            f"NOT {managed} AND NOT {organization}", "n.run_id", sequence=("knowledge_tasks", "n.rowid")),
        PendingSource("native", "knowledge", "knowledge_tasks n", "n.task_id", "n.task_id",
            json_text(dialect, "n.spec_json", "scope"), "n.result_ref_json IS NULL AND n.cancellation_json IS NULL",
            f"NOT {reading} AND NOT {logical}", sequence=("knowledge_tasks", "n.rowid")),
        PendingSource("trace", "knowledge_trace", "auxiliary_commands c", "c.command_id", "c.command_id", None,
            "c.operation='trace_export' AND c.delivered=0", fields=
            f"{json_text(dialect, 'c.payload', 'knowledge_task_id')} AS task_id", scope_lookup=trace_scope,
            sequence=("auxiliary_commands", "c.ordinal")),
        PendingSource("user", "knowledge_user_task", "knowledge_user_tasks t", "t.key", "t.operation_id", "t.scope_json",
            f"{user_work} AND NOT ({organizing}) AND ({admitted})", user_pending(dialect, "p"),
            "t.key,t.status,t.parent_acquisition_key", sequence=("knowledge_user_tasks", "t.sequence")),
        PendingSource("user_new", "knowledge_user_task", "knowledge_user_tasks t", "t.key", "t.operation_id", "t.scope_json",
            f"{user_work} AND NOT ({organizing}) AND NOT ({admitted})", user_pending(dialect, "p"),
            "t.key,t.status,t.parent_acquisition_key", sequence=("knowledge_user_tasks", "t.sequence"), inflight=inflight),
        PendingSource("user_organization", "knowledge_user_task", "knowledge_user_tasks t", "t.key", "t.operation_id", "t.scope_json",
            f"{user_work} AND {organizing}", user_pending(dialect, "p"),
            "t.key,t.status,t.parent_acquisition_key", sequence=("knowledge_user_tasks", "t.sequence")),
        PendingSource("search", "knowledge_search", "knowledge_searches t", "t.key", "t.operation_id", "t.scope_json",
            "t.result_json IS NULL", sequence=("knowledge_searches", "t.rowid")),
        PendingSource("overview", "knowledge_overview", "knowledge_overviews t", "t.key", "t.operation_id", "t.scope_json",
            "t.status IN ('pending','running','waiting','paused')", f"NOT {managed} AND p.control_state='active'",
            reading_state_sql(dialect, "overview") + " AS control_state", sequence=("knowledge_overviews", "t.rowid")),
        PendingSource("synthesis", "knowledge_synthesis", "knowledge_syntheses t", "t.key", "t.operation_id", "t.scope_json",
            "t.status IN ('pending','running','waiting','paused')", f"NOT {managed} AND p.control_state='active'",
            reading_state_sql(dialect, "synthesis") + " AS control_state", sequence=("knowledge_syntheses", "t.rowid")),
        PendingSource("semantic", "knowledge_semantic", "knowledge_embedding_configuration t", "t.key", "t.key", "t.scope_json",
            "t.configuration_json<>'null'", fields="t.configuration_json",
            sequence=("knowledge_embedding_configuration", "t.rowid"), one_per_scope=True),
        PendingSource("maintenance", "knowledge_maintenance", "knowledge_maintenance_scopes t",
            "t.key", "t.key", "t.scope_json", "TRUE", fields="t.source_cursor,t.scan_json",
            sequence=("knowledge_maintenance_scopes", "t.rowid"), one_per_scope=True),
    )
