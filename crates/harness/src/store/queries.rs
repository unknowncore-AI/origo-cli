//! Native domain queries. Each statement has explicit SQLite and PostgreSQL semantics.
//! Raw JSON is stored as text; indexes and filters use each engine's JSON operators.
use aros_storage::Sql;
#[path = "job_queries.rs"]
mod job_queries;
pub use job_queries::*;

pub const BUDGET_SCHEMA: Sql<'static> = Sql::new(
    "budget_schema",
    r#"CREATE TABLE IF NOT EXISTS budget_groups(
        group_id TEXT PRIMARY KEY,scope TEXT NOT NULL,max_total_tokens INTEGER,revision INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS budget_session_owners(group_id TEXT PRIMARY KEY REFERENCES budget_groups(group_id),session_id TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS run_budget_groups(
        run_id TEXT PRIMARY KEY REFERENCES runs(run_id),group_id TEXT NOT NULL REFERENCES budget_groups(group_id));
        CREATE INDEX IF NOT EXISTS budget_members ON run_budget_groups(group_id);
        CREATE TABLE IF NOT EXISTS budget_commands(command_id TEXT PRIMARY KEY,request TEXT NOT NULL,response TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS attempt_usage(attempt_id TEXT PRIMARY KEY REFERENCES model_attempts(attempt_id),
        run_id TEXT REFERENCES runs(run_id),input_tokens INTEGER,output_tokens INTEGER,total_tokens INTEGER);
        CREATE INDEX IF NOT EXISTS usage_by_run ON attempt_usage(run_id);
        CREATE INDEX IF NOT EXISTS model_attempts_requesting ON model_attempts(attempt_id) WHERE status='requesting';"#,
    r#"CREATE TABLE IF NOT EXISTS budget_groups(group_id TEXT PRIMARY KEY,scope TEXT NOT NULL,max_total_tokens BIGINT,revision BIGINT NOT NULL);
CREATE TABLE IF NOT EXISTS budget_session_owners(group_id TEXT PRIMARY KEY REFERENCES budget_groups(group_id),session_id TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS run_budget_groups(run_id TEXT PRIMARY KEY REFERENCES runs(run_id),group_id TEXT NOT NULL REFERENCES budget_groups(group_id));
CREATE INDEX IF NOT EXISTS budget_members ON run_budget_groups(group_id);
CREATE TABLE IF NOT EXISTS budget_commands(command_id TEXT PRIMARY KEY,request TEXT NOT NULL,response TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS attempt_usage(attempt_id TEXT PRIMARY KEY REFERENCES model_attempts(attempt_id),run_id TEXT REFERENCES runs(run_id),input_tokens BIGINT,output_tokens BIGINT,total_tokens BIGINT,usage_source TEXT);
CREATE INDEX IF NOT EXISTS usage_by_run ON attempt_usage(run_id);
CREATE INDEX IF NOT EXISTS model_attempts_requesting ON model_attempts(attempt_id) WHERE status='requesting';"#,
);

pub const USAGE_COLUMNS: Sql<'static> = Sql::new(
    "usage_columns",
    r#"PRAGMA table_info(attempt_usage)"#,
    r#"SELECT ordinal_position,column_name FROM information_schema.columns WHERE table_schema=current_schema() AND table_name='attempt_usage' ORDER BY ordinal_position"#,
);

pub const ADD_USAGE_SOURCE: Sql<'static> = Sql::new(
    "add_usage_source",
    r#"ALTER TABLE attempt_usage ADD COLUMN usage_source TEXT"#,
    r#"ALTER TABLE attempt_usage ADD COLUMN usage_source TEXT"#,
);

pub const SEED_USAGE: Sql<'static> = Sql::new(
    "seed_usage",
    r#"INSERT INTO attempt_usage(attempt_id,run_id)
        SELECT a.attempt_id,t.run_id FROM model_attempts a JOIN turns t ON t.turn_id=a.turn_id
        WHERE a.rowid IN (
            SELECT m.rowid FROM model_attempts m
            WHERE NOT EXISTS(SELECT 1 FROM attempt_usage u WHERE u.attempt_id=m.attempt_id)
        )"#,
    r#"INSERT INTO attempt_usage(attempt_id,run_id) SELECT a.attempt_id,t.run_id FROM model_attempts a JOIN turns t ON t.turn_id=a.turn_id WHERE NOT EXISTS(SELECT 1 FROM attempt_usage u WHERE u.attempt_id=a.attempt_id)"#,
);

pub const UNNORMALIZED_USAGE: Sql<'static> = Sql::new(
    "unnormalized_usage",
    r#"SELECT attempt_id FROM attempt_usage WHERE usage_source IS NULL"#,
    r#"SELECT attempt_id FROM attempt_usage WHERE usage_source IS NULL"#,
);

pub const ATTEMPT_USAGE_CONTEXT: Sql<'static> = Sql::new(
    "attempt_usage_context",
    r#"SELECT t.run_id,a.response,m.config,a.operation_key FROM model_attempts a
         LEFT JOIN turns t ON t.turn_id=a.turn_id LEFT JOIN attempt_models m ON m.attempt_id=a.attempt_id
         WHERE a.attempt_id=?1"#,
    r#"SELECT t.run_id,a.response,m.config,a.operation_key FROM model_attempts a LEFT JOIN turns t ON t.turn_id=a.turn_id LEFT JOIN attempt_models m ON m.attempt_id=a.attempt_id WHERE a.attempt_id=$1"#,
);

pub const ATTEMPT_STREAM_USAGE: Sql<'static> = Sql::new(
    "attempt_stream_usage",
    r#"SELECT event FROM events
            WHERE run_id=?1 AND json_extract(event,'$.kind')='model_delta'
            AND json_extract(event,'$.data.attempt_id')=?2 ORDER BY seq"#,
    r#"SELECT event FROM events WHERE run_id=$1 AND index_data::jsonb->>'kind'='model_delta' AND index_data::jsonb#>>'{data,attempt_id}'=$2 ORDER BY seq"#,
);

pub const UPDATE_USAGE: Sql<'static> = Sql::new(
    "update_usage",
    r#"UPDATE attempt_usage SET input_tokens=?2,output_tokens=?3,total_tokens=?4,usage_source=?5 WHERE attempt_id=?1"#,
    r#"UPDATE attempt_usage SET input_tokens=$2,output_tokens=$3,total_tokens=$4,usage_source=$5 WHERE attempt_id=$1"#,
);

pub const BUDGET_CONFIGURATION: Sql<'static> = Sql::new(
    "budget_configuration",
    "SELECT b.scope,b.max_total_tokens,b.revision,o.session_id FROM budget_groups b LEFT JOIN budget_session_owners o ON o.group_id=b.group_id WHERE b.group_id=?1",
    "SELECT b.scope,b.max_total_tokens,b.revision,o.session_id FROM budget_groups b LEFT JOIN budget_session_owners o ON o.group_id=b.group_id WHERE b.group_id=$1",
);

// Only settled reported counters contribute. Unknown totals retain their known
// input/output lower bound; retired usage already carries that exact projection.
// Select member/operation attempt IDs through their existing indexes first;
// an OR across the two owners otherwise scans unrelated attempt history.
pub const BUDGET_EXHAUSTED: Sql<'static> = Sql::new(
    "budget_known_consumption",
    r#"WITH meters AS (
        SELECT u.total_tokens,u.input_tokens,u.output_tokens FROM attempt_usage u
        JOIN model_attempts a ON a.attempt_id=u.attempt_id
        WHERE a.status!='requesting' AND u.attempt_id IN (
            SELECT attempt_id FROM attempt_usage
            WHERE run_id IN (SELECT run_id FROM run_budget_groups WHERE group_id=?1)
            UNION
            SELECT attempt_id FROM model_attempts
            WHERE operation_key IN (SELECT operation_key FROM model_operations WHERE budget_group_id=?1))
        UNION ALL
        SELECT total_tokens,input_tokens,output_tokens FROM imported_attempt_usage
        WHERE status!='requesting' AND run_id IN (SELECT run_id FROM run_budget_groups WHERE group_id=?1)
    ), amounts AS (
        SELECT COALESCE(total_tokens,COALESCE(input_tokens,0)+COALESCE(output_tokens,0)) AS tokens FROM meters
        UNION ALL
        SELECT json_extract(usage,'$.known_total_tokens') FROM retired_run_usage
        WHERE group_id=?1 AND usage IS NOT NULL
    ) SELECT COALESCE(SUM(tokens),0)>=?2 FROM amounts"#,
    r#"WITH meters AS (
        SELECT u.total_tokens,u.input_tokens,u.output_tokens FROM attempt_usage u
        JOIN model_attempts a ON a.attempt_id=u.attempt_id
        WHERE a.status!='requesting' AND u.attempt_id IN (
            SELECT attempt_id FROM attempt_usage
            WHERE run_id IN (SELECT run_id FROM run_budget_groups WHERE group_id=$1)
            UNION
            SELECT attempt_id FROM model_attempts
            WHERE operation_key IN (SELECT operation_key FROM model_operations WHERE budget_group_id=$1))
        UNION ALL
        SELECT total_tokens,input_tokens,output_tokens FROM imported_attempt_usage
        WHERE status!='requesting' AND run_id IN (SELECT run_id FROM run_budget_groups WHERE group_id=$1)
    ), amounts AS (
        SELECT COALESCE(total_tokens::numeric,COALESCE(input_tokens,0)::numeric+COALESCE(output_tokens,0)::numeric) AS tokens FROM meters
        UNION ALL
        SELECT (usage::jsonb->>'known_total_tokens')::numeric FROM retired_run_usage
        WHERE group_id=$1 AND usage IS NOT NULL
    ) SELECT COALESCE(SUM(tokens),0)>=$2::bigint FROM amounts"#,
);

pub const RUN_BUDGET: Sql<'static> = Sql::new(
    "run_budget",
    r#"SELECT group_id FROM run_budget_groups WHERE run_id=?1"#,
    r#"SELECT group_id FROM run_budget_groups WHERE run_id=$1"#,
);

pub const BIND_BUDGET: Sql<'static> = Sql::new(
    "bind_budget",
    r#"INSERT OR IGNORE INTO run_budget_groups VALUES(?1,?2)"#,
    r#"INSERT INTO run_budget_groups(run_id,group_id) VALUES($1,$2) ON CONFLICT DO NOTHING"#,
);

pub const BUDGET_COMMAND: Sql<'static> = Sql::new(
    "budget_command",
    r#"SELECT request,response FROM budget_commands WHERE command_id=?1"#,
    r#"SELECT request,response FROM budget_commands WHERE command_id=$1"#,
);

pub const INSERT_BUDGET_COMMAND: Sql<'static> = Sql::new(
    "insert_budget_command",
    r#"INSERT INTO budget_commands VALUES(?1,?2,?3)"#,
    r#"INSERT INTO budget_commands(command_id,request,response) VALUES($1,$2,$3)"#,
);

pub const READY_BUDGET_MEMBERS: Sql<'static> = Sql::new(
    "ready_budget_members",
    r#"SELECT b.run_id FROM run_budget_groups b JOIN runs r ON r.run_id=b.run_id WHERE b.group_id=?1 AND json_extract(r.snapshot,'$.status')='ready'"#,
    r#"SELECT b.run_id FROM run_budget_groups b JOIN runs r ON r.run_id=b.run_id WHERE b.group_id=$1 AND r.snapshot::jsonb->>'status'='ready'"#,
);

pub const BUDGET_REVISION: Sql<'static> = Sql::new(
    "budget_revision",
    r#"SELECT scope,revision FROM budget_groups WHERE group_id=?1"#,
    r#"SELECT scope,revision FROM budget_groups WHERE group_id=$1"#,
);

pub const UPSERT_BUDGET: Sql<'static> = Sql::new(
    "upsert_budget",
    r#"INSERT INTO budget_groups VALUES(?1,?2,?3,?4) ON CONFLICT(group_id) DO UPDATE SET scope=excluded.scope,max_total_tokens=excluded.max_total_tokens,revision=excluded.revision"#,
    r#"INSERT INTO budget_groups(group_id,scope,max_total_tokens,revision) VALUES($1,$2,$3,$4) ON CONFLICT(group_id) DO UPDATE SET scope=excluded.scope,max_total_tokens=excluded.max_total_tokens,revision=excluded.revision"#,
);

pub const BUDGET_MEMBERS: Sql<'static> = Sql::new(
    "budget_members",
    r#"SELECT run_id FROM run_budget_groups WHERE group_id=?1"#,
    r#"SELECT run_id FROM run_budget_groups WHERE group_id=$1"#,
);

pub const CONTEXT_BOUNDARY: Sql<'static> = Sql::new(
    "context_boundary",
    r#"SELECT turn_boundary FROM context_archives WHERE run_id=?1 AND context_version=?2"#,
    r#"SELECT turn_boundary FROM context_archives WHERE run_id=$1 AND context_version=$2"#,
);

pub const CONTEXT_OBSERVED_USAGE: Sql<'static> = Sql::new(
    "context_observed_usage",
    r#"SELECT u.input_tokens,u.output_tokens,a.request FROM model_attempts a
                 JOIN turns t ON t.turn_id=a.turn_id
                 JOIN attempt_usage u ON u.attempt_id=a.attempt_id
                 JOIN attempt_models m ON m.attempt_id=a.attempt_id
                 WHERE t.run_id=?1 AND t.ordinal>?2 AND a.status='completed'
                   AND u.input_tokens IS NOT NULL AND m.config=?3
                 ORDER BY t.ordinal DESC,a.rowid DESC LIMIT 1"#,
    r#"SELECT u.input_tokens,u.output_tokens,a.request FROM model_attempts a JOIN turns t ON t.turn_id=a.turn_id JOIN attempt_usage u ON u.attempt_id=a.attempt_id JOIN attempt_models m ON m.attempt_id=a.attempt_id WHERE t.run_id=$1 AND t.ordinal>$2 AND a.status='completed' AND u.input_tokens IS NOT NULL AND m.config=$3 ORDER BY t.ordinal DESC,a.row_order DESC LIMIT 1"#,
);

pub const INITIAL_CONTEXT_REFRESH: Sql<'static> = Sql::new(
    "initial_context_refresh",
    r#"SELECT COALESCE(json_extract(event,'$.data.initial_context_refresh'),0) FROM events
       WHERE run_id=?1 AND json_extract(event,'$.kind') IN ('created','context_changed') ORDER BY seq DESC LIMIT 1"#,
    r#"SELECT CASE WHEN index_data::jsonb#>>'{data,initial_context_refresh}'='true' THEN 1 ELSE 0 END FROM events
       WHERE run_id=$1 AND index_data::jsonb->>'kind' IN ('created','context_changed') ORDER BY seq DESC LIMIT 1"#,
);

pub const PENDING_EXTERNAL_TOOL: Sql<'static> = Sql::new(
    "pending_external_tool",
    r#"SELECT call FROM tool_calls WHERE run_id=?1 AND status IN ('external','human') ORDER BY rowid"#,
    r#"SELECT call FROM tool_calls WHERE run_id=$1 AND status IN ('external','human') ORDER BY row_order"#,
);

pub const PENDING_DEPENDENCY_CALL: Sql<'static> = Sql::new(
    "pending_dependency_call",
    "SELECT EXISTS(SELECT 1 FROM tool_calls WHERE run_id=?1 AND tool_call_id=?2 AND status IN ('external','human'))",
    "SELECT EXISTS(SELECT 1 FROM tool_calls WHERE run_id=$1 AND tool_call_id=$2 AND status IN ('external','human'))",
);

pub const HAS_REQUESTING_ATTEMPT: Sql<'static> = Sql::new(
    "has_requesting_attempt",
    r#"SELECT EXISTS(SELECT 1 FROM model_attempts a JOIN turns t ON a.turn_id=t.turn_id WHERE t.run_id=?1 AND a.status='requesting')"#,
    r#"SELECT EXISTS(SELECT 1 FROM model_attempts a JOIN turns t ON a.turn_id=t.turn_id WHERE t.run_id=$1 AND a.status='requesting')"#,
);

pub const UPDATE_RETRY_REQUEST: Sql<'static> = Sql::new(
    "update_retry_request",
    r#"UPDATE turns SET request=?2 WHERE run_id=?1 AND status='retryable'"#,
    r#"UPDATE turns SET request=$2 WHERE run_id=$1 AND status='retryable'"#,
);

pub const DEFER_TOOL: Sql<'static> = Sql::new(
    "defer_tool",
    r#"UPDATE tool_calls SET status=?2 WHERE tool_call_id=?1 AND status='running'"#,
    r#"UPDATE tool_calls SET status=$2 WHERE tool_call_id=$1 AND status='running'"#,
);

pub const WAITING_TOOL_KIND: Sql<'static> = Sql::new(
    "waiting_tool_kind",
    r#"SELECT status FROM tool_calls WHERE run_id=?1 AND status IN ('human','external') ORDER BY CASE status WHEN 'human' THEN 0 ELSE 1 END LIMIT 1"#,
    r#"SELECT status FROM tool_calls WHERE run_id=$1 AND status IN ('human','external') ORDER BY CASE status WHEN 'human' THEN 0 ELSE 1 END LIMIT 1"#,
);

pub const COST_SCHEMA: Sql<'static> = Sql::new(
    "cost_schema",
    r#"CREATE TABLE IF NOT EXISTS attempt_costs(attempt_id TEXT PRIMARY KEY REFERENCES model_attempts(attempt_id),run_id TEXT REFERENCES runs(run_id),projection TEXT NOT NULL,reference_usage TEXT);CREATE INDEX IF NOT EXISTS costs_by_run ON attempt_costs(run_id);"#,
    r#"CREATE TABLE IF NOT EXISTS attempt_costs(attempt_id TEXT PRIMARY KEY REFERENCES model_attempts(attempt_id),run_id TEXT REFERENCES runs(run_id),projection TEXT NOT NULL,reference_usage TEXT,row_order BIGSERIAL NOT NULL UNIQUE);CREATE INDEX IF NOT EXISTS costs_by_run ON attempt_costs(run_id);"#,
);

pub const HAS_REFERENCE_USAGE: Sql<'static> = Sql::new(
    "has_reference_usage",
    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('attempt_costs') WHERE name='reference_usage')",
    "SELECT EXISTS(SELECT 1 FROM information_schema.columns WHERE table_schema=current_schema() AND table_name='attempt_costs' AND column_name='reference_usage')",
);

pub const ADD_REFERENCE_USAGE: Sql<'static> = Sql::new(
    "add_reference_usage",
    "ALTER TABLE attempt_costs ADD COLUMN reference_usage TEXT",
    "ALTER TABLE attempt_costs ADD COLUMN reference_usage TEXT",
);

pub const UNPROJECTED_COSTS: Sql<'static> = Sql::new(
    "unprojected_costs",
    r#"SELECT a.attempt_id FROM model_attempts a
        WHERE a.status!='requesting' AND a.rowid IN (
            SELECT m.rowid FROM model_attempts m
            WHERE NOT EXISTS(SELECT 1 FROM attempt_costs c WHERE c.attempt_id=m.attempt_id)
        )"#,
    r#"SELECT a.attempt_id FROM model_attempts a WHERE a.status!='requesting' AND NOT EXISTS(SELECT 1 FROM attempt_costs c WHERE c.attempt_id=a.attempt_id)"#,
);

pub const COST_CONTEXT: Sql<'static> = Sql::new(
    "cost_context",
    r#"SELECT a.attempt_id,t.run_id,m.config,a.response,u.input_tokens,u.output_tokens,u.usage_source,a.started_at,CASE WHEN json_extract(m.config,'$.base_url') LIKE 'https://dashscope.aliyuncs.com%' THEN a.request END FROM model_attempts a LEFT JOIN turns t ON t.turn_id=a.turn_id LEFT JOIN attempt_models m ON m.attempt_id=a.attempt_id JOIN attempt_usage u ON u.attempt_id=a.attempt_id WHERE a.attempt_id IN (SELECT value FROM json_each(?1))"#,
    r#"SELECT a.attempt_id,t.run_id,m.config,a.response,u.input_tokens,u.output_tokens,u.usage_source,a.started_at,CASE WHEN m.config::jsonb->>'base_url' LIKE 'https://dashscope.aliyuncs.com%' THEN a.request END FROM model_attempts a LEFT JOIN turns t ON t.turn_id=a.turn_id LEFT JOIN attempt_models m ON m.attempt_id=a.attempt_id JOIN attempt_usage u ON u.attempt_id=a.attempt_id WHERE a.attempt_id IN (SELECT jsonb_array_elements_text($1::jsonb))"#,
);

pub const UPSERT_COST: Sql<'static> = Sql::new(
    "upsert_cost",
    r#"INSERT INTO attempt_costs(attempt_id,run_id,projection,reference_usage) VALUES(?1,?2,?3,?4) ON CONFLICT(attempt_id) DO UPDATE SET projection=excluded.projection,reference_usage=excluded.reference_usage"#,
    r#"INSERT INTO attempt_costs(attempt_id,run_id,projection,reference_usage) VALUES($1,$2,$3,$4) ON CONFLICT(attempt_id) DO UPDATE SET projection=excluded.projection,reference_usage=excluded.reference_usage"#,
);

pub const FILL_REFERENCE_USAGE: Sql<'static> = Sql::new(
    "fill_reference_usage",
    "UPDATE attempt_costs SET reference_usage=?2 WHERE attempt_id=?1 AND reference_usage IS NULL",
    "UPDATE attempt_costs SET reference_usage=$2 WHERE attempt_id=$1 AND reference_usage IS NULL",
);

pub const STREAM_COUNTERS: Sql<'static> = Sql::new(
    "stream_counters",
    r#"SELECT COALESCE(json_extract(event,'$.data.data.usage'),json_extract(event,'$.data.data.usageMetadata'),json_extract(event,'$.data.data.message.usage'),json_extract(event,'$.data.data.delta.usage'),json_extract(event,'$.data.data.response.usage'),json_extract(event,'$.data.data.metadata.usage')) FROM events WHERE run_id=?1 AND json_extract(event,'$.kind')='model_delta' AND json_extract(event,'$.data.attempt_id')=?2 ORDER BY seq"#,
    r#"SELECT index_data::jsonb->>'usage_json' FROM events WHERE run_id=$1 AND index_data::jsonb->>'kind'='model_delta' AND index_data::jsonb#>>'{data,attempt_id}'=$2 ORDER BY seq"#,
);

pub const RUN_COSTS: Sql<'static> = Sql::new(
    "run_costs",
    r#"SELECT projection FROM (SELECT projection,1 AS origin,rowid AS ordinal FROM attempt_costs WHERE run_id=?1 UNION ALL SELECT projection,0 AS origin,rowid AS ordinal FROM imported_attempt_usage WHERE run_id=?1) ORDER BY origin,ordinal LIMIT ?2 OFFSET ?3"#,
    r#"SELECT projection FROM (SELECT projection,1 AS origin,row_order AS ordinal FROM attempt_costs WHERE run_id=$1 UNION ALL SELECT projection,0 AS origin,ROW_NUMBER() OVER (ORDER BY attempt_id) AS ordinal FROM imported_attempt_usage WHERE run_id=$1) AS costs ORDER BY origin,ordinal LIMIT $2 OFFSET $3"#,
);

pub const RUN_IDENTITY: Sql<'static> = Sql::new(
    "run_identity",
    r#"SELECT json_extract(snapshot,'$.spec.scope'),COALESCE(json_extract(snapshot,'$.spec.domain'),'{}') FROM runs WHERE run_id=?1"#,
    r#"WITH selected_run AS MATERIALIZED (SELECT snapshot::jsonb AS snapshot FROM runs WHERE run_id=$1)
       SELECT (snapshot#>'{spec,scope}')::text,COALESCE((snapshot#>'{spec,domain}')::text,'{}') FROM selected_run"#,
);

pub const RUN_DOMAIN_STATE: Sql<'static> = Sql::new(
    "run_domain_state",
    r#"SELECT json_extract(r.snapshot,'$.status'),d.state,d.interruption IS NOT NULL FROM runs r
         LEFT JOIN run_domains d ON d.domain_key=json_array(
             json_extract(r.snapshot,'$.spec.scope.user_id'),
             json_extract(r.snapshot,'$.spec.scope.workspace_id'),
             json_extract(r.snapshot,'$.spec.domain.session_id'))
             AND (COALESCE(json_extract(r.snapshot,'$.spec.domain.kind'),'')!='observer' OR json_extract(r.snapshot,'$.spec.domain.follow_session_control')=1) WHERE r.run_id=?1"#,
    r#"WITH selected_run AS MATERIALIZED (SELECT snapshot::jsonb AS snapshot FROM runs WHERE run_id=$1)
       SELECT r.snapshot->>'status',d.state,d.interruption IS NOT NULL FROM selected_run r
       LEFT JOIN run_domains d ON d.domain_key::jsonb=jsonb_build_array(r.snapshot#>>'{spec,scope,user_id}',r.snapshot#>>'{spec,scope,workspace_id}',r.snapshot#>>'{spec,domain,session_id}')
         AND (COALESCE(r.snapshot#>>'{spec,domain,kind}','')<>'observer' OR r.snapshot#>>'{spec,domain,follow_session_control}'='true')"#,
);

pub const RUN_CONTROL_VIEW: Sql<'static> = Sql::new(
    "run_control_view",
    r#"SELECT json_extract(r.snapshot,'$.status'),json_extract(r.snapshot,'$.revision'),
              json_extract(r.snapshot,'$.waiting_reason'),d.state,
              (SELECT CASE WHEN a.status='requesting' OR (a.status IN ('failed','cancelled','interrupted') AND EXISTS(
            SELECT 1 FROM events d WHERE d.run_id=e.run_id AND d.seq>e.seq
              AND json_extract(d.event,'$.kind')='model_delta'
              AND json_extract(d.event,'$.data.attempt_id')=a.attempt_id)) THEN e.seq-1 END
          FROM events e JOIN model_attempts a ON a.attempt_id=json_extract(e.event,'$.data.attempt_id')
          WHERE e.run_id=?1 AND json_extract(e.event,'$.kind')='turn_started'
          ORDER BY e.seq DESC LIMIT 1),
              (SELECT COALESCE(MAX(seq),0) FROM events WHERE run_id=r.run_id),
              json_extract(r.snapshot,'$.error'),json_extract(r.snapshot,'$.spec.domain'),d.revision,d.interruption,
              (SELECT a.attempt_id FROM model_attempts a JOIN turns t ON t.turn_id=a.turn_id
               WHERE t.run_id=r.run_id AND a.status='requesting' ORDER BY a.started_at DESC LIMIT 1) FROM runs r
       LEFT JOIN run_domains d ON d.domain_key=json_array(
           json_extract(r.snapshot,'$.spec.scope.user_id'),
           json_extract(r.snapshot,'$.spec.scope.workspace_id'),
           json_extract(r.snapshot,'$.spec.domain.session_id'))
             AND (COALESCE(json_extract(r.snapshot,'$.spec.domain.kind'),'')!='observer' OR json_extract(r.snapshot,'$.spec.domain.follow_session_control')=1) WHERE r.run_id=?1"#,
    r#"WITH selected_run AS MATERIALIZED (SELECT run_id,snapshot::jsonb AS snapshot FROM runs WHERE run_id=$1)
       SELECT r.snapshot->>'status',(r.snapshot->>'revision')::bigint,
              r.snapshot->>'waiting_reason',d.state,
              (SELECT CASE WHEN a.status='requesting' OR (a.status IN ('failed','cancelled','interrupted') AND EXISTS(
            SELECT 1 FROM events d WHERE d.run_id=e.run_id AND d.seq>e.seq
              AND d.index_data::jsonb->>'kind'='model_delta'
              AND d.index_data::jsonb#>>'{data,attempt_id}'=a.attempt_id)) THEN e.seq-1 END
          FROM events e JOIN model_attempts a ON a.attempt_id=e.index_data::jsonb#>>'{data,attempt_id}'
          WHERE e.run_id=$1 AND e.index_data::jsonb->>'kind'='turn_started'
          ORDER BY e.seq DESC LIMIT 1),
              (SELECT COALESCE(MAX(seq),0) FROM events WHERE run_id=r.run_id),
              r.snapshot->>'error',(r.snapshot#>'{spec,domain}')::text,d.revision,d.interruption,
              (SELECT a.attempt_id FROM model_attempts a JOIN turns t ON t.turn_id=a.turn_id
               WHERE t.run_id=r.run_id AND a.status='requesting' ORDER BY a.started_at DESC LIMIT 1) FROM selected_run r
       LEFT JOIN run_domains d ON d.domain_key::jsonb=jsonb_build_array(
           r.snapshot#>>'{spec,scope,user_id}',r.snapshot#>>'{spec,scope,workspace_id}',
           r.snapshot#>>'{spec,domain,session_id}') AND (COALESCE(r.snapshot#>>'{spec,domain,kind}','')<>'observer' OR r.snapshot#>>'{spec,domain,follow_session_control}'='true')"#,
);

pub const DOMAIN_STATE: Sql<'static> = Sql::new(
    "domain_state",
    r#"SELECT state FROM run_domains WHERE domain_key=?1"#,
    r#"SELECT state FROM run_domains WHERE domain_key=$1"#,
);

pub const UPSERT_PRIOR_PAUSE: Sql<'static> = Sql::new(
    "upsert_prior_pause",
    r#"INSERT INTO run_domain_pauses VALUES(?1,?2) ON CONFLICT(run_id) DO UPDATE SET prior=excluded.prior"#,
    r#"INSERT INTO run_domain_pauses(run_id,prior) VALUES($1,$2) ON CONFLICT(run_id) DO UPDATE SET prior=excluded.prior"#,
);

pub const DOMAIN_COMMAND: Sql<'static> = Sql::new(
    "domain_command",
    r#"SELECT request,response FROM run_domain_commands WHERE command_id=?1"#,
    r#"SELECT request,response FROM run_domain_commands WHERE command_id=$1"#,
);

pub const DOMAIN_CONTROL_STATE: Sql<'static> = Sql::new(
    "domain_control_state",
    "SELECT state,revision,interruption FROM run_domains WHERE domain_key=?1",
    "SELECT state,revision,interruption FROM run_domains WHERE domain_key=$1",
);

pub const REGISTER_DOMAIN_INTERRUPTION: Sql<'static> = Sql::new(
    "register_domain_interruption",
    "INSERT INTO run_domains(domain_key,state,revision,interruption) VALUES(?1,'running',1,?2) ON CONFLICT(domain_key) DO UPDATE SET interruption=excluded.interruption,revision=run_domains.revision+1 WHERE run_domains.interruption IS NULL",
    "INSERT INTO run_domains(domain_key,state,revision,interruption) VALUES($1,'running',1,$2) ON CONFLICT(domain_key) DO UPDATE SET interruption=excluded.interruption,revision=run_domains.revision+1 WHERE run_domains.interruption IS NULL",
);

pub const CLEAR_DOMAIN_INTERRUPTION: Sql<'static> = Sql::new(
    "clear_domain_interruption",
    "UPDATE run_domains SET interruption=NULL WHERE domain_key=?1",
    "UPDATE run_domains SET interruption=NULL WHERE domain_key=$1",
);

pub const UPSERT_DOMAIN: Sql<'static> = Sql::new(
    "upsert_domain",
    r#"INSERT INTO run_domains(domain_key,state,revision) VALUES(?1,?2,?3) ON CONFLICT(domain_key) DO UPDATE SET state=excluded.state,revision=excluded.revision"#,
    r#"INSERT INTO run_domains(domain_key,state,revision) VALUES($1,$2,$3) ON CONFLICT(domain_key) DO UPDATE SET state=excluded.state,revision=excluded.revision"#,
);

pub const DOMAIN_RUNS: Sql<'static> = Sql::new(
    "domain_runs",
    r#"SELECT run_id FROM runs WHERE json_extract(snapshot,'$.spec.scope.user_id')=?1 AND json_extract(snapshot,'$.spec.scope.workspace_id')=?2 AND json_extract(snapshot,'$.spec.domain.session_id')=?3 AND (COALESCE(json_extract(snapshot,'$.spec.domain.kind'),'')!='observer' OR json_extract(snapshot,'$.spec.domain.follow_session_control')=1) AND json_extract(snapshot,'$.status') NOT IN ('completed','cancelled','failed') ORDER BY rowid"#,
    r#"SELECT run_id FROM runs WHERE snapshot::jsonb#>>'{spec,scope,user_id}'=$1 AND snapshot::jsonb#>>'{spec,scope,workspace_id}'=$2 AND snapshot::jsonb#>>'{spec,domain,session_id}'=$3 AND (COALESCE(snapshot::jsonb#>>'{spec,domain,kind}','')<>'observer' OR snapshot::jsonb#>>'{spec,domain,follow_session_control}'='true') AND snapshot::jsonb->>'status' NOT IN ('completed','cancelled','failed') ORDER BY row_order"#,
);

pub const PRIOR_PAUSE: Sql<'static> = Sql::new(
    "prior_pause",
    r#"SELECT prior FROM run_domain_pauses WHERE run_id=?1"#,
    r#"SELECT prior FROM run_domain_pauses WHERE run_id=$1"#,
);

pub const DELETE_PRIOR_PAUSE: Sql<'static> = Sql::new(
    "delete_prior_pause",
    r#"DELETE FROM run_domain_pauses WHERE run_id=?1"#,
    r#"DELETE FROM run_domain_pauses WHERE run_id=$1"#,
);

pub const INSERT_DOMAIN_COMMAND: Sql<'static> = Sql::new(
    "insert_domain_command",
    r#"INSERT INTO run_domain_commands VALUES(?1,?2,?3)"#,
    r#"INSERT INTO run_domain_commands(command_id,request,response) VALUES($1,$2,$3)"#,
);

pub const JOB_SCHEMA: Sql<'static> = Sql::new(
    "job_schema",
    r#"CREATE TABLE IF NOT EXISTS job_watches(execution_id TEXT PRIMARY KEY,run_id TEXT NOT NULL,tool_call_id TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS job_watches_by_run ON job_watches(run_id,execution_id);
            CREATE INDEX IF NOT EXISTS job_producers_by_domain ON runs(json_extract(snapshot,'$.spec.scope.user_id'),json_extract(snapshot,'$.spec.scope.workspace_id'),json_extract(snapshot,'$.spec.domain.session_id'),json_extract(snapshot,'$.spec.scope.project_id'),json_extract(snapshot,'$.spec.domain.loop_id')) WHERE json_extract(snapshot,'$.status') NOT IN ('completed','failed','cancelled');
            CREATE TABLE IF NOT EXISTS job_results(sequence INTEGER PRIMARY KEY AUTOINCREMENT,delivery_id TEXT NOT NULL UNIQUE,execution_id TEXT NOT NULL UNIQUE,payload TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS job_delivery_commands(command_id TEXT PRIMARY KEY,request TEXT NOT NULL,response TEXT NOT NULL);"#,
    r#"CREATE TABLE IF NOT EXISTS job_watches(execution_id TEXT PRIMARY KEY,run_id TEXT NOT NULL,tool_call_id TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS job_watches_by_run ON job_watches(run_id,execution_id);
CREATE INDEX IF NOT EXISTS job_producers_by_domain ON runs((snapshot::jsonb#>>'{spec,scope,user_id}'),(snapshot::jsonb#>>'{spec,scope,workspace_id}'),(snapshot::jsonb#>>'{spec,domain,session_id}'),(snapshot::jsonb#>>'{spec,scope,project_id}'),(snapshot::jsonb#>>'{spec,domain,loop_id}')) WHERE snapshot::jsonb->>'status' NOT IN ('completed','failed','cancelled');
CREATE TABLE IF NOT EXISTS job_results(sequence BIGSERIAL PRIMARY KEY,delivery_id TEXT NOT NULL UNIQUE,execution_id TEXT NOT NULL UNIQUE,payload TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS job_delivery_commands(command_id TEXT PRIMARY KEY,request TEXT NOT NULL,response TEXT NOT NULL);"#,
);

// Run once in the Store's schema transaction. Modern writers persist the
// complete create request and register a job before starting its execution.
pub const JOB_BACKFILL: Sql<'static> = Sql::new(
    "legacy job delivery backfill",
    r#"UPDATE command_receipts SET request=json_set(request,'$.request.initial_job_deliveries',json('[]'))
        WHERE json_extract(request,'$.op')='create' AND json_type(request,'$.request.initial_job_deliveries') IS NULL;
    INSERT OR IGNORE INTO job_watches SELECT execution_id,run_id,tool_call_id FROM tool_calls
        WHERE json_extract(call,'$.name')='job' AND json_extract(call,'$.arguments.action') IN ('start','environment_prepare') AND execution_id IS NOT NULL;"#,
    r#"UPDATE command_receipts SET request=jsonb_set(request::jsonb,'{request,initial_job_deliveries}','[]'::jsonb)::text WHERE request::jsonb->>'op'='create' AND request::jsonb#>'{request,initial_job_deliveries}' IS NULL;
    INSERT INTO job_watches(execution_id,run_id,tool_call_id) SELECT execution_id,run_id,tool_call_id FROM tool_calls WHERE index_data::jsonb->>'name'='job' AND index_data::jsonb#>>'{arguments,action}' IN ('start','environment_prepare') AND execution_id IS NOT NULL ON CONFLICT DO NOTHING;"#,
);

pub const INSERT_JOB_WATCH: Sql<'static> = Sql::new(
    "insert_job_watch",
    r#"INSERT OR IGNORE INTO job_watches VALUES(?1,?2,?3)"#,
    r#"INSERT INTO job_watches(execution_id,run_id,tool_call_id) VALUES($1,$2,$3) ON CONFLICT DO NOTHING"#,
);

pub const DELETE_JOB_WATCH: Sql<'static> = Sql::new(
    "delete_job_watch",
    r#"DELETE FROM job_watches WHERE execution_id=?1"#,
    r#"DELETE FROM job_watches WHERE execution_id=$1"#,
);

pub const INSERT_JOB_RESULT: Sql<'static> = Sql::new(
    "insert_job_result",
    r#"INSERT OR IGNORE INTO job_results(delivery_id,execution_id,payload) VALUES(?1,?2,'{}') RETURNING sequence"#,
    r#"INSERT INTO job_results(delivery_id,execution_id,payload) VALUES($1,$2,'{}') ON CONFLICT DO NOTHING RETURNING sequence"#,
);

pub const UPDATE_JOB_SEQUENCE: Sql<'static> = Sql::new(
    "update_job_sequence",
    r#"UPDATE job_results SET payload=?1,index_data=?3 WHERE sequence=?2"#,
    r#"UPDATE job_results SET payload=$1,index_data=$3 WHERE sequence=$2"#,
);

pub const JOB_INBOX: Sql<'static> = Sql::new(
    "job_inbox",
    r#"SELECT payload FROM job_results WHERE sequence>?1
            AND json_extract(payload,'$.delivered_to_run_id') IS NULL
            AND (?2 IS NULL OR json_extract(payload,'$.domain.session_id')=?2)
            AND (?4 IS NULL OR json_extract(payload,'$.scope.user_id')=?4) ORDER BY sequence LIMIT ?3"#,
    r#"SELECT payload FROM job_results WHERE sequence>$1 AND index_data::jsonb->>'delivered_to_run_id' IS NULL AND ($2::text IS NULL OR index_data::jsonb#>>'{domain,session_id}'=$2) AND ($4::text IS NULL OR index_data::jsonb#>>'{scope,user_id}'=$4) ORDER BY sequence LIMIT $3"#,
);

pub const JOB_RESULT: Sql<'static> = Sql::new(
    "job_result",
    r#"SELECT payload FROM job_results WHERE delivery_id=?1"#,
    r#"SELECT payload FROM job_results WHERE delivery_id=$1"#,
);

pub const JOB_COMMAND: Sql<'static> = Sql::new(
    "job_command",
    r#"SELECT request,response FROM job_delivery_commands WHERE command_id=?1"#,
    r#"SELECT request,response FROM job_delivery_commands WHERE command_id=$1"#,
);

pub const INSERT_JOB_COMMAND: Sql<'static> = Sql::new(
    "insert_job_command",
    r#"INSERT INTO job_delivery_commands(command_id,request,response,index_data) VALUES(?1,?2,?3,?4)"#,
    r#"INSERT INTO job_delivery_commands(command_id,request,response,index_data) VALUES($1,$2,$3,$4)"#,
);

pub const OWN_JOB_RESULTS: Sql<'static> = Sql::new(
    "own_job_results",
    r#"SELECT delivery_id FROM job_results WHERE json_extract(payload,'$.origin_run_id')=?1 AND json_extract(payload,'$.delivered_to_run_id') IS NULL ORDER BY sequence LIMIT 4"#,
    r#"SELECT delivery_id FROM job_results WHERE index_data::jsonb->>'origin_run_id'=$1 AND index_data::jsonb->>'delivered_to_run_id' IS NULL ORDER BY sequence LIMIT 4"#,
);

pub const NEXT_INPUT_ORDINAL: Sql<'static> = Sql::new(
    "next_input_ordinal",
    r#"SELECT COALESCE(MAX(ordinal),0)+1 FROM inputs WHERE run_id=?1"#,
    r#"SELECT COALESCE(MAX(ordinal),0)+1 FROM inputs WHERE run_id=$1"#,
);

pub const INSERT_INPUT: Sql<'static> = Sql::new(
    "insert_input",
    r#"INSERT INTO inputs(message_id,run_id,message,ordinal) VALUES(?1,?2,?3,?4)"#,
    r#"INSERT INTO inputs(message_id,run_id,message,ordinal) VALUES($1,$2,$3,$4)"#,
);

pub const ACK_JOB_RESULT: Sql<'static> = Sql::new(
    "ack_job_result",
    r#"UPDATE job_results SET payload=?1,index_data=?3 WHERE delivery_id=?2"#,
    r#"UPDATE job_results SET payload=$1,index_data=$3 WHERE delivery_id=$2"#,
);

pub const RUN_EXISTS: Sql<'static> = Sql::new(
    "run_exists",
    r#"SELECT EXISTS(SELECT 1 FROM runs WHERE run_id=?1)"#,
    r#"SELECT EXISTS(SELECT 1 FROM runs WHERE run_id=$1)"#,
);

pub const INSERT_RUN: Sql<'static> = Sql::new(
    "insert_run",
    r#"INSERT INTO runs(run_id,snapshot) VALUES (?1,?2)"#,
    r#"INSERT INTO runs(run_id,snapshot) VALUES($1,$2)"#,
);

pub const LIST_RUNS: Sql<'static> = Sql::new(
    "list_runs",
    r#"SELECT snapshot,(SELECT COALESCE(MAX(seq),0) FROM events WHERE events.run_id=run_snapshot_parts.run_id),NULL,initial_messages,messages,result FROM run_snapshot_parts ORDER BY row_order DESC LIMIT ?1"#,
    r#"SELECT snapshot,(SELECT COALESCE(MAX(seq),0) FROM events WHERE events.run_id=run_snapshot_parts.run_id),NULL,initial_messages,messages,result FROM run_snapshot_parts ORDER BY row_order DESC LIMIT $1"#,
);

pub const RUNNABLE_RUNS: Sql<'static> = Sql::new(
    "runnable_runs",
    r#"SELECT snapshot,(SELECT COALESCE(MAX(seq),0) FROM events WHERE events.run_id=run_snapshot_parts.run_id),NULL,initial_messages,messages,result FROM run_snapshot_parts WHERE json_extract(snapshot,'$.status') IN ('ready','running','cancelling') OR (json_extract(snapshot,'$.status')='waiting' AND json_extract(snapshot,'$.waiting_reason') IN ('tools','recovery','host_shutdown')) ORDER BY row_order"#,
    r#"SELECT snapshot,(SELECT COALESCE(MAX(seq),0) FROM events WHERE events.run_id=run_snapshot_parts.run_id),NULL,initial_messages,messages,result FROM run_snapshot_parts WHERE snapshot::jsonb->>'status' IN ('ready','running','cancelling') OR (snapshot::jsonb->>'status'='waiting' AND snapshot::jsonb->>'waiting_reason' IN ('tools','recovery','host_shutdown')) ORDER BY row_order"#,
);

pub const ACTIVE_RUN_IDS: Sql<'static> = Sql::new(
    "active_run_ids",
    r#"SELECT run_id FROM runs WHERE json_extract(snapshot,'$.status') IN ('ready','running')"#,
    r#"SELECT run_id FROM runs WHERE snapshot::jsonb->>'status' IN ('ready','running')"#,
);

pub const RUNNABLE_RUN_IDS: Sql<'static> = Sql::new(
    "runnable_run_ids",
    r#"SELECT run_id FROM runs WHERE json_extract(snapshot,'$.status') IN ('ready','running','cancelling') OR (json_extract(snapshot,'$.status')='waiting' AND json_extract(snapshot,'$.waiting_reason') IN ('tools','recovery','host_shutdown')) ORDER BY rowid"#,
    r#"SELECT run_id FROM runs WHERE snapshot::jsonb->>'status' IN ('ready','running','cancelling') OR (snapshot::jsonb->>'status'='waiting' AND snapshot::jsonb->>'waiting_reason' IN ('tools','recovery','host_shutdown')) ORDER BY row_order"#,
);

pub const EVENTS: Sql<'static> = Sql::new(
    "events",
    r#"SELECT event FROM events WHERE run_id=?1 AND seq>?2 ORDER BY seq LIMIT ?3"#,
    r#"SELECT event FROM events WHERE run_id=$1 AND seq>$2 ORDER BY seq LIMIT $3"#,
);

pub const EVENT_SIZES: Sql<'static> = Sql::new(
    "event_page_sizes",
    r#"SELECT seq,length(CAST(event AS BLOB)) FROM events WHERE run_id=?1 AND seq>?2 ORDER BY seq LIMIT ?3"#,
    r#"SELECT seq,octet_length(event) FROM events WHERE run_id=$1 AND seq>$2 ORDER BY seq LIMIT $3"#,
);

pub const EVENT_RANGE: Sql<'static> = Sql::new(
    "event_page_range",
    r#"SELECT event FROM events WHERE run_id=?1 AND seq>?2 AND seq<=?3 ORDER BY seq"#,
    r#"SELECT event FROM events WHERE run_id=$1 AND seq>$2 AND seq<=$3 ORDER BY seq"#,
);

pub const INPUT_BY_ID: Sql<'static> = Sql::new(
    "input_by_id",
    r#"SELECT run_id,message FROM inputs WHERE message_id=?1"#,
    r#"SELECT run_id,message FROM inputs WHERE message_id=$1"#,
);

pub const INSERT_INPUT_SPACED: Sql<'static> = Sql::new(
    "insert_input_spaced",
    r#"INSERT INTO inputs(message_id,run_id,message,ordinal) VALUES (?1,?2,?3,?4)"#,
    r#"INSERT INTO inputs(message_id,run_id,message,ordinal) VALUES($1,$2,$3,$4)"#,
);

pub const HAS_UNCERTAIN_TOOL: Sql<'static> = Sql::new(
    "has_uncertain_tool",
    r#"SELECT EXISTS(SELECT 1 FROM tool_calls WHERE run_id=?1 AND status='uncertain')"#,
    r#"SELECT EXISTS(SELECT 1 FROM tool_calls WHERE run_id=$1 AND status='uncertain')"#,
);

pub const HAS_EXECUTION: Sql<'static> = Sql::new(
    "has_execution",
    r#"SELECT EXISTS(SELECT 1 FROM tool_calls WHERE run_id=?1 AND execution_id IS NOT NULL AND (status='running' OR (EXISTS(SELECT 1 FROM job_watches w WHERE w.execution_id=tool_calls.execution_id AND w.run_id=tool_calls.run_id AND w.tool_call_id=tool_calls.tool_call_id) AND NOT EXISTS(SELECT 1 FROM job_results r WHERE r.execution_id=tool_calls.execution_id))))"#,
    r#"SELECT EXISTS(SELECT 1 FROM tool_calls WHERE run_id=$1 AND execution_id IS NOT NULL AND (status='running' OR (EXISTS(SELECT 1 FROM job_watches w WHERE w.execution_id=tool_calls.execution_id AND w.run_id=tool_calls.run_id AND w.tool_call_id=tool_calls.tool_call_id) AND NOT EXISTS(SELECT 1 FROM job_results r WHERE r.execution_id=tool_calls.execution_id))))"#,
);

pub const RUN_CONTROL_STATE: Sql<'static> = Sql::new(
    "run_control_state",
    r#"SELECT json_extract(snapshot,'$.status'),json_extract(snapshot,'$.waiting_reason') FROM runs WHERE run_id=?1"#,
    r#"SELECT snapshot::jsonb->>'status',snapshot::jsonb->>'waiting_reason' FROM runs WHERE run_id=$1"#,
);

pub const PENDING_INPUTS: Sql<'static> = Sql::new(
    "pending_inputs",
    r#"SELECT message FROM inputs WHERE run_id=?1 AND applied=0 ORDER BY ordinal"#,
    r#"SELECT message FROM inputs WHERE run_id=$1 AND applied=0 ORDER BY ordinal"#,
);

pub const APPLY_INPUT: Sql<'static> = Sql::new(
    "apply_input",
    r#"UPDATE inputs SET applied=1 WHERE message_id=?1"#,
    r#"UPDATE inputs SET applied=1 WHERE message_id=$1"#,
);

pub const PENDING_TURN: Sql<'static> = Sql::new(
    "pending_turn",
    r#"SELECT turn_id,request FROM turns WHERE run_id=?1 AND status IN ('requesting','retryable') ORDER BY ordinal DESC LIMIT 1"#,
    r#"SELECT turn_id,request FROM turns WHERE run_id=$1 AND status IN ('requesting','retryable') ORDER BY ordinal DESC LIMIT 1"#,
);

pub const HAS_PENDING_TURN: Sql<'static> = Sql::new(
    "has_pending_turn",
    r#"SELECT EXISTS(SELECT 1 FROM turns WHERE run_id=?1 AND status IN ('requesting','retryable'))"#,
    r#"SELECT EXISTS(SELECT 1 FROM turns WHERE run_id=$1 AND status IN ('requesting','retryable'))"#,
);

pub const TURN_EXISTS: Sql<'static> = Sql::new(
    "turn_exists",
    r#"SELECT EXISTS(SELECT 1 FROM turns WHERE turn_id=?1)"#,
    r#"SELECT EXISTS(SELECT 1 FROM turns WHERE turn_id=$1)"#,
);

pub const INSERT_TURN: Sql<'static> = Sql::new(
    "insert_turn",
    r#"INSERT INTO turns(turn_id,run_id,ordinal,status,request) VALUES (?1,?2,?3,'requesting',?4)"#,
    r#"INSERT INTO turns(turn_id,run_id,ordinal,status,request) VALUES($1,$2,$3,'requesting',$4)"#,
);

pub const REQUEST_TURN: Sql<'static> = Sql::new(
    "request_turn",
    r#"UPDATE turns SET status='requesting' WHERE turn_id=?1"#,
    r#"UPDATE turns SET status='requesting' WHERE turn_id=$1"#,
);

pub const INSERT_ATTEMPT: Sql<'static> = Sql::new(
    "insert_attempt",
    r#"INSERT INTO model_attempts(attempt_id,turn_id,status,started_at,request) VALUES (?1,?2,'requesting',?3,?4)"#,
    r#"INSERT INTO model_attempts(attempt_id,turn_id,status,started_at,request) VALUES($1,$2,'requesting',$3,$4)"#,
);

pub const INSERT_ATTEMPT_MODEL: Sql<'static> = Sql::new(
    "insert_attempt_model",
    r#"INSERT INTO attempt_models(attempt_id,config) VALUES (?1,?2)"#,
    r#"INSERT INTO attempt_models(attempt_id,config) VALUES($1,$2)"#,
);

pub const INSERT_ATTEMPT_USAGE: Sql<'static> = Sql::new(
    "insert_attempt_usage",
    r#"INSERT INTO attempt_usage(attempt_id,run_id) VALUES(?1,?2)"#,
    r#"INSERT INTO attempt_usage(attempt_id,run_id) VALUES($1,$2)"#,
);

pub const COMPLETE_ATTEMPT: Sql<'static> = Sql::new(
    "complete_attempt",
    r#"UPDATE model_attempts SET status='completed',finished_at=?2,response=?3,error=NULL WHERE attempt_id=?1"#,
    r#"UPDATE model_attempts SET status='completed',finished_at=$2,response=$3,error=NULL WHERE attempt_id=$1"#,
);

pub const RESPOND_TURN: Sql<'static> = Sql::new(
    "respond_turn",
    // The Turn request is an unfinished-turn recovery buffer. Exact wire
    // requests belong to model_attempts, including failed attempts. Once the
    // response is committed, release only a byte-identical duplicate; older
    // imported requests without an attempt copy must remain available.
    r#"UPDATE turns SET status='responded',response=?2,usage=?3,
       request=CASE WHEN EXISTS(SELECT 1 FROM model_attempts a
         WHERE a.turn_id=turns.turn_id AND a.request=turns.request)
         THEN '{}' ELSE request END WHERE turn_id=?1"#,
    r#"UPDATE turns SET status='responded',response=$2,usage=$3,
       request=CASE WHEN EXISTS(SELECT 1 FROM model_attempts a
         WHERE a.turn_id=turns.turn_id AND a.request=turns.request)
         THEN '{}' ELSE request END WHERE turn_id=$1"#,
);

pub const FINAL_USAGE: Sql<'static> = Sql::new(
    "final_usage",
    r#"UPDATE attempt_usage SET input_tokens=?2,output_tokens=?3,total_tokens=?4,usage_source='response' WHERE attempt_id=?1"#,
    r#"UPDATE attempt_usage SET input_tokens=$2,output_tokens=$3,total_tokens=$4,usage_source='response' WHERE attempt_id=$1"#,
);

pub const INSERT_TOOL: Sql<'static> = Sql::new(
    "insert_tool",
    r#"INSERT INTO tool_calls(tool_call_id,run_id,turn_id,position,call,status,index_data) VALUES (?1,?2,?3,?4,?5,'pending',?6)"#,
    r#"INSERT INTO tool_calls(tool_call_id,run_id,turn_id,position,call,status,index_data) VALUES($1,$2,$3,$4,$5,'pending',$6)"#,
);

pub const FAIL_ATTEMPT: Sql<'static> = Sql::new(
    "fail_attempt",
    r#"UPDATE model_attempts SET status=?2,finished_at=?3,error=?4 WHERE attempt_id=?1"#,
    r#"UPDATE model_attempts SET status=$2,finished_at=$3,error=$4 WHERE attempt_id=$1"#,
);

pub const ATTEMPT_ERROR_SETTLED: Sql<'static> = Sql::new(
    "settled model attempt error",
    "SELECT EXISTS(SELECT 1 FROM model_attempts a JOIN turns t ON t.turn_id=a.turn_id WHERE t.run_id=?1 AND t.turn_id=?2 AND a.attempt_id=?3 AND a.status=?4 AND a.error=?5)",
    "SELECT EXISTS(SELECT 1 FROM model_attempts a JOIN turns t ON t.turn_id=a.turn_id WHERE t.run_id=$1 AND t.turn_id=$2 AND a.attempt_id=$3 AND a.status=$4 AND a.error::jsonb=$5::jsonb)",
);

pub const RETRY_TURN: Sql<'static> = Sql::new(
    "retry_turn",
    r#"UPDATE turns SET status='retryable' WHERE turn_id=?1"#,
    r#"UPDATE turns SET status='retryable' WHERE turn_id=$1"#,
);

pub const LATEST_RESPONSE: Sql<'static> = Sql::new(
    "latest_response",
    r#"SELECT t.response,(SELECT json_extract(m.config,'$.provider')
        FROM model_attempts a JOIN attempt_models m ON m.attempt_id=a.attempt_id
        WHERE a.turn_id=t.turn_id AND a.status='completed' ORDER BY a.rowid DESC LIMIT 1)
        FROM turns t WHERE t.run_id=?1 ORDER BY t.ordinal DESC LIMIT 1"#,
    r#"SELECT t.response,(SELECT m.config::jsonb->>'provider'
        FROM model_attempts a JOIN attempt_models m ON m.attempt_id=a.attempt_id
        WHERE a.turn_id=t.turn_id AND a.status='completed' ORDER BY a.row_order DESC LIMIT 1)
        FROM turns t WHERE t.run_id=$1 ORDER BY t.ordinal DESC LIMIT 1"#,
);

// Completion needs the last role/tool boundary, not the full native history.
pub const ANSWER_BOUNDARY: Sql<'static> = Sql::new(
    "answer_boundary",
    r#"SELECT COALESCE((SELECT json_extract(body,'$.role')='assistant'
          AND COALESCE(json_array_length(body,'$.tool_calls'),0)=0
        FROM run_messages WHERE run_id=?1 ORDER BY ordinal DESC LIMIT 1),0),
        t.response,(SELECT json_extract(m.config,'$.provider')
          FROM model_attempts a JOIN attempt_models m ON m.attempt_id=a.attempt_id
          WHERE a.turn_id=t.turn_id AND a.status='completed' ORDER BY a.rowid DESC LIMIT 1)
        FROM runs r LEFT JOIN turns t ON t.turn_id=(
          SELECT turn_id FROM turns WHERE run_id=?1 ORDER BY ordinal DESC LIMIT 1)
        WHERE r.run_id=?1"#,
    r#"SELECT COALESCE((SELECT index_data::jsonb->>'role'='assistant'
          AND COALESCE((index_data::jsonb->>'tool_call_count')::bigint,0)=0
        FROM run_messages WHERE run_id=$1 ORDER BY ordinal DESC LIMIT 1),false),
        t.response,(SELECT m.config::jsonb->>'provider'
          FROM model_attempts a JOIN attempt_models m ON m.attempt_id=a.attempt_id
          WHERE a.turn_id=t.turn_id AND a.status='completed' ORDER BY a.row_order DESC LIMIT 1)
        FROM runs r LEFT JOIN turns t ON t.turn_id=(
          SELECT turn_id FROM turns WHERE run_id=$1 ORDER BY ordinal DESC LIMIT 1)
        WHERE r.run_id=$1"#,
);

pub const HAS_INPUTS: Sql<'static> = Sql::new(
    "has_inputs",
    r#"SELECT EXISTS(SELECT 1 FROM inputs WHERE run_id=?1 AND applied=0)"#,
    r#"SELECT EXISTS(SELECT 1 FROM inputs WHERE run_id=$1 AND applied=0)"#,
);

pub const TOOL_ASSETS: Sql<'static> = Sql::new(
    "tool_assets",
    r#"SELECT COALESCE(json_extract(result,'$.assets'),'[]') FROM tool_calls WHERE run_id=?1 AND result IS NOT NULL ORDER BY rowid"#,
    r#"SELECT COALESCE(index_data::jsonb->>'assets_json','[]') FROM tool_calls WHERE run_id=$1 AND result IS NOT NULL ORDER BY row_order"#,
);

pub const EXECUTION_IDS: Sql<'static> = Sql::new(
    "execution_ids",
    r#"SELECT execution_id FROM tool_calls WHERE run_id=?1 AND execution_id IS NOT NULL AND (status='running' OR (EXISTS(SELECT 1 FROM job_watches w WHERE w.execution_id=tool_calls.execution_id AND w.run_id=tool_calls.run_id AND w.tool_call_id=tool_calls.tool_call_id) AND NOT EXISTS(SELECT 1 FROM job_results r WHERE r.execution_id=tool_calls.execution_id)))"#,
    r#"SELECT execution_id FROM tool_calls WHERE run_id=$1 AND execution_id IS NOT NULL AND (status='running' OR (EXISTS(SELECT 1 FROM job_watches w WHERE w.execution_id=tool_calls.execution_id AND w.run_id=tool_calls.run_id AND w.tool_call_id=tool_calls.tool_call_id) AND NOT EXISTS(SELECT 1 FROM job_results r WHERE r.execution_id=tool_calls.execution_id)))"#,
);

pub const RECOVERY_RUN_IDS: Sql<'static> = Sql::new(
    "recovery_run_ids",
    r#"SELECT run_id FROM runs WHERE json_extract(snapshot,'$.status')='running'
        OR (json_extract(snapshot,'$.status')='waiting' AND json_extract(snapshot,'$.waiting_reason') IN ('budget','budget_group'))
       UNION
       SELECT r.run_id FROM runs r JOIN (
         SELECT run_id FROM turns WHERE status='requesting'
         UNION SELECT run_id FROM tool_calls WHERE execution_id IS NULL
           AND rowid IN (SELECT rowid FROM tool_calls WHERE status='running')
       ) interrupted ON interrupted.run_id=r.run_id
       WHERE json_extract(r.snapshot,'$.status') NOT IN ('completed','cancelled','failed')"#,
    r#"SELECT run_id FROM runs WHERE snapshot::jsonb->>'status'='running'
        OR (snapshot::jsonb->>'status'='waiting' AND snapshot::jsonb->>'waiting_reason' IN ('budget','budget_group'))
       UNION
       SELECT r.run_id FROM runs r JOIN (
         SELECT run_id FROM turns WHERE status='requesting'
         UNION SELECT run_id FROM tool_calls WHERE status='running' AND execution_id IS NULL
       ) interrupted ON interrupted.run_id=r.run_id
       WHERE r.snapshot::jsonb->>'status' NOT IN ('completed','cancelled','failed')"#,
);

pub const INTERRUPTED_TOOLS: Sql<'static> = Sql::new(
    "interrupted_tools",
    r#"SELECT tool_call_id,call FROM tool_calls WHERE run_id=?1 AND status='running' AND execution_id IS NULL"#,
    r#"SELECT tool_call_id,call FROM tool_calls WHERE run_id=$1 AND status='running' AND execution_id IS NULL"#,
);

pub const UPDATE_TOOL_STATUS: Sql<'static> = Sql::new(
    "update_tool_status",
    r#"UPDATE tool_calls SET status=?2 WHERE tool_call_id=?1"#,
    r#"UPDATE tool_calls SET status=$2 WHERE tool_call_id=$1"#,
);

pub const REQUESTING_ATTEMPTS: Sql<'static> = Sql::new(
    "requesting_attempts",
    r#"SELECT attempt_id FROM model_attempts WHERE status='requesting' AND turn_id IN (SELECT turn_id FROM turns WHERE run_id=?1)"#,
    r#"SELECT attempt_id FROM model_attempts WHERE status='requesting' AND turn_id IN (SELECT turn_id FROM turns WHERE run_id=$1)"#,
);

pub const INTERRUPT_ATTEMPTS: Sql<'static> = Sql::new(
    "interrupt_attempts",
    r#"UPDATE model_attempts SET status='interrupted',finished_at=?2 WHERE status='requesting' AND turn_id IN (SELECT turn_id FROM turns WHERE run_id=?1)"#,
    r#"UPDATE model_attempts SET status='interrupted',finished_at=$2 WHERE status='requesting' AND turn_id IN (SELECT turn_id FROM turns WHERE run_id=$1)"#,
);

pub const RETRY_REQUESTING_TURNS: Sql<'static> = Sql::new(
    "retry_requesting_turns",
    r#"UPDATE turns SET status='retryable' WHERE run_id=?1 AND status='requesting'"#,
    r#"UPDATE turns SET status='retryable' WHERE run_id=$1 AND status='requesting'"#,
);

pub const HAS_RETRYABLE_TURN: Sql<'static> = Sql::new(
    "has_retryable_turn",
    r#"SELECT EXISTS(SELECT 1 FROM turns WHERE run_id=?1 AND status='retryable')"#,
    r#"SELECT EXISTS(SELECT 1 FROM turns WHERE run_id=$1 AND status='retryable')"#,
);

pub const COMMAND_RECEIPT: Sql<'static> = Sql::new(
    "command_receipt",
    r#"SELECT request,snapshot FROM command_receipts WHERE command_id=?1"#,
    r#"SELECT request,snapshot FROM command_receipts WHERE command_id=$1"#,
);

pub const INSERT_COMMAND_RECEIPT: Sql<'static> = Sql::new(
    "insert_command_receipt",
    r#"INSERT INTO command_receipts(command_id,request,snapshot,index_data) VALUES (?1,?2,?3,?4)"#,
    r#"INSERT INTO command_receipts(command_id,request,snapshot,index_data) VALUES($1,$2,$3,$4)"#,
);

pub const MCP_RECONNECT_RUNS: Sql<'static> = Sql::new(
    "mcp_reconnect_runs",
    r#"SELECT run_id FROM runs WHERE json_extract(snapshot,'$.waiting_reason')='mcp_reconnect' AND json_extract(snapshot,'$.error.details.server_id')=?1"#,
    r#"SELECT run_id FROM runs WHERE snapshot::jsonb->>'waiting_reason'='mcp_reconnect' AND snapshot::jsonb#>>'{error,details,server_id}'=$1"#,
);

pub const MCP_PENDING_CALL: Sql<'static> = Sql::new(
    "mcp_pending_call",
    r#"SELECT call FROM tool_calls WHERE run_id=?1 AND tool_call_id=?2 AND status!='completed'"#,
    r#"SELECT call FROM tool_calls WHERE run_id=$1 AND tool_call_id=$2 AND status!='completed'"#,
);

pub const MCP_LIVE_CALLS: Sql<'static> = Sql::new(
    "mcp_live_calls",
    r#"SELECT tool_call_id FROM tool_calls WHERE run_id=?1 AND status!='completed' AND (json_extract(call,'$.name')='mcp' OR json_extract(call,'$.name') LIKE 'mcp_%')"#,
    r#"SELECT tool_call_id FROM tool_calls WHERE run_id=$1 AND status!='completed' AND (index_data::jsonb->>'name'='mcp' OR index_data::jsonb->>'name' LIKE 'mcp_%')"#,
);

pub const ROUTE_ATTEMPTS: Sql<'static> = Sql::new(
    "route_attempts",
    r#"SELECT COUNT(*) FROM model_attempts a JOIN attempt_models m ON m.attempt_id=a.attempt_id WHERE a.turn_id=?1 AND m.config=?2"#,
    r#"SELECT COUNT(*) FROM model_attempts a JOIN attempt_models m ON m.attempt_id=a.attempt_id WHERE a.turn_id=$1 AND m.config=$2"#,
);

pub const NEXT_EVENT_SEQUENCE: Sql<'static> = Sql::new(
    "next_event_sequence",
    r#"SELECT COALESCE(MAX(seq),0)+1 FROM events WHERE run_id=?1"#,
    r#"SELECT COALESCE(MAX(seq),0)+1 FROM events WHERE run_id=$1"#,
);

pub const INSERT_EVENT: Sql<'static> = Sql::new(
    "insert_event",
    r#"INSERT INTO events(run_id,seq,event,index_data) VALUES (?1,?2,?3,?4)"#,
    r#"INSERT INTO events(run_id,seq,event,index_data) VALUES($1,$2,$3,$4)"#,
);

pub const BASE_SCHEMA: Sql<'static> = Sql::new(
    "base_schema",
    r#"PRAGMA foreign_keys=ON;
             PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS harness_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT OR IGNORE INTO harness_meta VALUES ('schema_version', '1');
             CREATE TABLE IF NOT EXISTS runs (
               run_id TEXT PRIMARY KEY, snapshot TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS run_contexts(run_id TEXT NOT NULL REFERENCES runs(run_id),kind TEXT NOT NULL,body TEXT NOT NULL,PRIMARY KEY(run_id,kind));
CREATE TABLE IF NOT EXISTS run_messages(run_id TEXT NOT NULL REFERENCES runs(run_id),ordinal BIGINT NOT NULL,body TEXT NOT NULL,PRIMARY KEY(run_id,ordinal));
             CREATE INDEX IF NOT EXISTS runs_by_domain ON runs(json_extract(snapshot,'$.spec.scope.user_id'),json_extract(snapshot,'$.spec.scope.workspace_id'),json_extract(snapshot,'$.spec.domain.session_id'));
             CREATE INDEX IF NOT EXISTS runs_by_creation ON runs(json_extract(snapshot,'$.created_at') DESC,run_id DESC);
             CREATE INDEX IF NOT EXISTS runs_recovery_state ON runs(run_id) WHERE json_extract(snapshot,'$.status')='running' OR (json_extract(snapshot,'$.status')='waiting' AND json_extract(snapshot,'$.waiting_reason') IN ('budget','budget_group'));
             CREATE TABLE IF NOT EXISTS run_domains (domain_key TEXT PRIMARY KEY, state TEXT NOT NULL, revision INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS run_domain_commands (command_id TEXT PRIMARY KEY, request TEXT NOT NULL, response TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS run_domain_pauses (run_id TEXT PRIMARY KEY, prior TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS command_receipts (
               command_id TEXT PRIMARY KEY, request TEXT NOT NULL, snapshot TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS events (
               run_id TEXT NOT NULL REFERENCES runs(run_id), seq INTEGER NOT NULL,
               event TEXT NOT NULL, PRIMARY KEY(run_id,seq)
             );
             CREATE TABLE IF NOT EXISTS turns (
               turn_id TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES runs(run_id),
               ordinal INTEGER NOT NULL, status TEXT NOT NULL,
               request TEXT NOT NULL, response TEXT, usage TEXT,
               UNIQUE(run_id,ordinal)
             );
             CREATE TABLE IF NOT EXISTS model_operations (
               operation_key TEXT PRIMARY KEY, request TEXT NOT NULL, budget_group_id TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS model_operations_budget ON model_operations(budget_group_id);
             CREATE TABLE IF NOT EXISTS model_attempts (
               attempt_id TEXT PRIMARY KEY, turn_id TEXT REFERENCES turns(turn_id),
               operation_key TEXT REFERENCES model_operations(operation_key),
               status TEXT NOT NULL, started_at TEXT NOT NULL, finished_at TEXT,
               response TEXT, error TEXT, request TEXT
             );
             CREATE TABLE IF NOT EXISTS attempt_models (
               attempt_id TEXT PRIMARY KEY REFERENCES model_attempts(attempt_id), config TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS tool_calls (
               tool_call_id TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES runs(run_id),
               turn_id TEXT NOT NULL REFERENCES turns(turn_id), position INTEGER NOT NULL,
               call TEXT NOT NULL, execution_id TEXT, status TEXT NOT NULL, result TEXT
             );
             CREATE INDEX IF NOT EXISTS events_by_kind ON events(run_id,json_extract(event,'$.kind'),seq);
             CREATE INDEX IF NOT EXISTS events_by_attempt ON events(run_id,json_extract(event,'$.data.attempt_id'),seq) WHERE json_extract(event,'$.kind')='model_delta';
             CREATE INDEX IF NOT EXISTS model_attempts_by_turn ON model_attempts(turn_id);
             CREATE INDEX IF NOT EXISTS tools_by_run ON tool_calls(run_id,turn_id,position);
             CREATE INDEX IF NOT EXISTS tools_by_name ON tool_calls(json_extract(call,'$.name'));
             CREATE INDEX IF NOT EXISTS tools_statistics ON tool_calls(run_id,json_extract(call,'$.name'),status,json_extract(result,'$.is_error'));
             CREATE TABLE IF NOT EXISTS inputs (
               message_id TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES runs(run_id),
               message TEXT NOT NULL, applied INTEGER NOT NULL DEFAULT 0,
               ordinal INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS inputs_by_run ON inputs(run_id,ordinal);
             CREATE INDEX IF NOT EXISTS inputs_pending_by_run ON inputs(run_id,ordinal) WHERE applied=0;
             CREATE INDEX IF NOT EXISTS turns_by_state ON turns(run_id,status,ordinal);
             CREATE INDEX IF NOT EXISTS tools_by_state ON tool_calls(run_id,status);"#,
    r#"CREATE TABLE IF NOT EXISTS harness_meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);
INSERT INTO harness_meta(key,value) VALUES('schema_version','1') ON CONFLICT DO NOTHING;
CREATE TABLE IF NOT EXISTS runs(run_id TEXT PRIMARY KEY,snapshot TEXT NOT NULL,row_order BIGSERIAL NOT NULL UNIQUE);
CREATE TABLE IF NOT EXISTS run_contexts(run_id TEXT NOT NULL REFERENCES runs(run_id),kind TEXT NOT NULL,body TEXT NOT NULL,PRIMARY KEY(run_id,kind));
CREATE TABLE IF NOT EXISTS run_messages(run_id TEXT NOT NULL REFERENCES runs(run_id),ordinal BIGINT NOT NULL,body TEXT NOT NULL,PRIMARY KEY(run_id,ordinal));
CREATE INDEX IF NOT EXISTS runs_by_domain ON runs((snapshot::jsonb#>>'{spec,scope,user_id}'),(snapshot::jsonb#>>'{spec,scope,workspace_id}'),(snapshot::jsonb#>>'{spec,domain,session_id}'));
CREATE INDEX IF NOT EXISTS runs_by_creation ON runs((snapshot::jsonb->>'created_at') DESC,run_id DESC);
CREATE INDEX IF NOT EXISTS runs_recovery_state ON runs(run_id) WHERE snapshot::jsonb->>'status'='running' OR (snapshot::jsonb->>'status'='waiting' AND snapshot::jsonb->>'waiting_reason' IN ('budget','budget_group'));
CREATE TABLE IF NOT EXISTS run_domains(domain_key TEXT PRIMARY KEY,state TEXT NOT NULL,revision BIGINT NOT NULL);
CREATE TABLE IF NOT EXISTS run_domain_commands(command_id TEXT PRIMARY KEY,request TEXT NOT NULL,response TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS run_domain_pauses(run_id TEXT PRIMARY KEY,prior TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS command_receipts(command_id TEXT PRIMARY KEY,request TEXT NOT NULL,snapshot TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS events(run_id TEXT NOT NULL REFERENCES runs(run_id),seq BIGINT NOT NULL,event TEXT NOT NULL,PRIMARY KEY(run_id,seq));
CREATE TABLE IF NOT EXISTS turns(turn_id TEXT PRIMARY KEY,run_id TEXT NOT NULL REFERENCES runs(run_id),ordinal BIGINT NOT NULL,status TEXT NOT NULL,request TEXT NOT NULL,response TEXT,usage TEXT,UNIQUE(run_id,ordinal));
CREATE TABLE IF NOT EXISTS model_operations(operation_key TEXT PRIMARY KEY,request TEXT NOT NULL,budget_group_id TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS model_operations_budget ON model_operations(budget_group_id);
CREATE TABLE IF NOT EXISTS model_attempts(attempt_id TEXT PRIMARY KEY,turn_id TEXT REFERENCES turns(turn_id),operation_key TEXT REFERENCES model_operations(operation_key),status TEXT NOT NULL,started_at TEXT NOT NULL,finished_at TEXT,response TEXT,error TEXT,request TEXT,row_order BIGSERIAL NOT NULL UNIQUE);
CREATE TABLE IF NOT EXISTS attempt_models(attempt_id TEXT PRIMARY KEY REFERENCES model_attempts(attempt_id),config TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS tool_calls(tool_call_id TEXT PRIMARY KEY,run_id TEXT NOT NULL REFERENCES runs(run_id),turn_id TEXT NOT NULL REFERENCES turns(turn_id),position BIGINT NOT NULL,call TEXT NOT NULL,execution_id TEXT,status TEXT NOT NULL,result TEXT,row_order BIGSERIAL NOT NULL UNIQUE);
CREATE INDEX IF NOT EXISTS model_attempts_by_turn ON model_attempts(turn_id,row_order);
CREATE INDEX IF NOT EXISTS tools_by_run ON tool_calls(run_id,turn_id,position);
CREATE TABLE IF NOT EXISTS inputs(message_id TEXT PRIMARY KEY,run_id TEXT NOT NULL REFERENCES runs(run_id),message TEXT NOT NULL,applied BIGINT NOT NULL DEFAULT 0,ordinal BIGINT NOT NULL);
CREATE INDEX IF NOT EXISTS inputs_by_run ON inputs(run_id,ordinal);
CREATE INDEX IF NOT EXISTS inputs_pending_by_run ON inputs(run_id,ordinal) WHERE applied=0;
CREATE INDEX IF NOT EXISTS turns_by_state ON turns(run_id,status,ordinal);
CREATE INDEX IF NOT EXISTS tools_by_state ON tool_calls(run_id,status);"#,
);

pub const HAS_ATTEMPT_REQUEST: Sql<'static> = Sql::new(
    "has_attempt_request",
    r#"SELECT EXISTS(SELECT 1 FROM pragma_table_info('model_attempts') WHERE name='request')"#,
    r#"SELECT EXISTS(SELECT 1 FROM information_schema.columns WHERE table_schema=current_schema() AND table_name='model_attempts' AND column_name='request')"#,
);

pub const ADD_ATTEMPT_REQUEST: Sql<'static> = Sql::new(
    "add_attempt_request",
    r#"ALTER TABLE model_attempts ADD COLUMN request TEXT"#,
    r#"ALTER TABLE model_attempts ADD COLUMN request TEXT"#,
);

pub const SCHEMA_VERSION: Sql<'static> = Sql::new(
    "schema_version",
    r#"SELECT value FROM harness_meta WHERE key='schema_version'"#,
    r#"SELECT value FROM harness_meta WHERE key='schema_version'"#,
);

pub const SNAPSHOT: Sql<'static> = Sql::new(
    "snapshot",
    r#"SELECT snapshot,(SELECT COALESCE(MAX(seq),0) FROM events WHERE run_id=?1),
         (SELECT CASE WHEN a.status='requesting' OR (a.status IN ('failed','cancelled') AND EXISTS(
            SELECT 1 FROM events d WHERE d.run_id=e.run_id AND d.seq>e.seq
              AND json_extract(d.event,'$.kind')='model_delta'
              AND json_extract(d.event,'$.data.attempt_id')=a.attempt_id)) THEN e.seq-1 END
          FROM events e JOIN model_attempts a ON a.attempt_id=json_extract(e.event,'$.data.attempt_id')
          WHERE e.run_id=?1 AND json_extract(e.event,'$.kind')='turn_started'
          ORDER BY e.seq DESC LIMIT 1),initial_messages,messages,result FROM run_snapshot_parts WHERE run_id=?1"#,
    r#"SELECT snapshot,(SELECT COALESCE(MAX(seq),0) FROM events WHERE run_id=$1),
         (SELECT CASE WHEN a.status='requesting' OR (a.status IN ('failed','cancelled') AND EXISTS(
            SELECT 1 FROM events d WHERE d.run_id=e.run_id AND d.seq>e.seq
              AND d.index_data::jsonb->>'kind'='model_delta'
              AND d.index_data::jsonb#>>'{data,attempt_id}'=a.attempt_id)) THEN e.seq-1 END
          FROM events e JOIN model_attempts a ON a.attempt_id=e.index_data::jsonb#>>'{data,attempt_id}'
          WHERE e.run_id=$1 AND e.index_data::jsonb->>'kind'='turn_started'
          ORDER BY e.seq DESC LIMIT 1),initial_messages,messages,result FROM run_snapshot_parts WHERE run_id=$1"#,
);

pub const STATE_SNAPSHOT: Sql<'static> = Sql::new(
    "state_snapshot",
    r#"SELECT snapshot,(SELECT COALESCE(MAX(seq),0) FROM events WHERE run_id=?1),
         (SELECT CASE WHEN a.status='requesting' OR (a.status IN ('failed','cancelled') AND EXISTS(
            SELECT 1 FROM events d WHERE d.run_id=e.run_id AND d.seq>e.seq
              AND json_extract(d.event,'$.kind')='model_delta'
              AND json_extract(d.event,'$.data.attempt_id')=a.attempt_id)) THEN e.seq-1 END
          FROM events e JOIN model_attempts a ON a.attempt_id=json_extract(e.event,'$.data.attempt_id')
          WHERE e.run_id=?1 AND json_extract(e.event,'$.kind')='turn_started'
          ORDER BY e.seq DESC LIMIT 1) FROM runs WHERE run_id=?1"#,
    r#"SELECT snapshot,(SELECT COALESCE(MAX(seq),0) FROM events WHERE run_id=$1),
         (SELECT CASE WHEN a.status='requesting' OR (a.status IN ('failed','cancelled') AND EXISTS(
            SELECT 1 FROM events d WHERE d.run_id=e.run_id AND d.seq>e.seq
              AND d.index_data::jsonb->>'kind'='model_delta'
              AND d.index_data::jsonb#>>'{data,attempt_id}'=a.attempt_id)) THEN e.seq-1 END
          FROM events e JOIN model_attempts a ON a.attempt_id=e.index_data::jsonb#>>'{data,attempt_id}'
          WHERE e.run_id=$1 AND e.index_data::jsonb->>'kind'='turn_started'
          ORDER BY e.seq DESC LIMIT 1) FROM runs WHERE run_id=$1"#,
);

pub const UPDATE_SNAPSHOT: Sql<'static> = Sql::new(
    "update_snapshot",
    r#"UPDATE runs SET snapshot=?2 WHERE run_id=?1"#,
    r#"UPDATE runs SET snapshot=$2 WHERE run_id=$1"#,
);

pub const DISPATCH_TOOLS: Sql<'static> = Sql::new(
    "dispatch_tools",
    r#"SELECT call,status,turn_id,position FROM tool_calls WHERE run_id=?1 AND status NOT IN ('completed','external','human') ORDER BY rowid"#,
    r#"SELECT call,status,turn_id,position FROM tool_calls WHERE run_id=$1 AND status NOT IN ('completed','external','human') ORDER BY row_order"#,
);

pub const DISPATCH_TOOL_STATE: Sql<'static> = Sql::new(
    "dispatch_tool_state",
    r#"SELECT status FROM tool_calls WHERE run_id=?1 AND tool_call_id=?2"#,
    r#"SELECT status FROM tool_calls WHERE run_id=$1 AND tool_call_id=$2"#,
);

pub const START_TOOL: Sql<'static> = Sql::new(
    "start_tool",
    r#"UPDATE tool_calls SET status='running',execution_id=?2 WHERE tool_call_id=?1 AND status='pending'"#,
    r#"UPDATE tool_calls SET status='running',execution_id=$2 WHERE tool_call_id=$1 AND status='pending'"#,
);

pub const RETRY_TOOL_WITHOUT_EXECUTION: Sql<'static> = Sql::new(
    "retry_tool_without_execution",
    r#"UPDATE tool_calls SET status='pending' WHERE tool_call_id=?1 AND execution_id IS NULL AND status='running'"#,
    r#"UPDATE tool_calls SET status='pending' WHERE tool_call_id=$1 AND execution_id IS NULL AND status='running'"#,
);

pub const DRAIN_EXECUTIONS: Sql<'static> = Sql::new(
    "drain_executions",
    r#"SELECT run_id,call,execution_id,status FROM tool_calls WHERE execution_id IS NOT NULL AND (?1 IS NULL OR run_id=?1) AND (status='running' OR (?1 IS NOT NULL AND EXISTS(SELECT 1 FROM job_watches w WHERE w.execution_id=tool_calls.execution_id AND w.run_id=tool_calls.run_id AND w.tool_call_id=tool_calls.tool_call_id) AND NOT EXISTS(SELECT 1 FROM job_results r WHERE r.execution_id=tool_calls.execution_id))) ORDER BY rowid"#,
    r#"SELECT run_id,call,execution_id,status FROM tool_calls WHERE execution_id IS NOT NULL AND ($1::text IS NULL OR run_id=$1) AND (status='running' OR ($1::text IS NOT NULL AND EXISTS(SELECT 1 FROM job_watches w WHERE w.execution_id=tool_calls.execution_id AND w.run_id=tool_calls.run_id AND w.tool_call_id=tool_calls.tool_call_id) AND NOT EXISTS(SELECT 1 FROM job_results r WHERE r.execution_id=tool_calls.execution_id))) ORDER BY row_order"#,
);

pub const RECOVERED_EXECUTIONS: Sql<'static> = Sql::new(
    "recovered_execution_observations",
    "SELECT run_id,call,execution_id,status FROM tool_calls WHERE run_id=?1 AND status='running' AND execution_id IS NOT NULL ORDER BY rowid",
    "SELECT run_id,call,execution_id,status FROM tool_calls WHERE run_id=$1 AND status='running' AND execution_id IS NOT NULL ORDER BY row_order",
);

pub const RECOVERED_EXECUTION_RUN_IDS: Sql<'static> = Sql::new(
    "recovered_execution_run_ids",
    "SELECT DISTINCT run_id FROM tool_calls WHERE status='running' AND execution_id IS NOT NULL ORDER BY run_id",
    "SELECT DISTINCT run_id FROM tool_calls WHERE status='running' AND execution_id IS NOT NULL ORDER BY run_id",
);

pub const RETRY_TOOL: Sql<'static> = Sql::new(
    "retry_tool",
    r#"UPDATE tool_calls SET status='pending' WHERE tool_call_id=?1"#,
    r#"UPDATE tool_calls SET status='pending' WHERE tool_call_id=$1"#,
);

pub const COMPLETE_TOOL: Sql<'static> = Sql::new(
    "complete_tool",
    r#"UPDATE tool_calls SET status='completed',result=?2,index_data=?3 WHERE tool_call_id=?1 AND status!='completed'"#,
    r#"UPDATE tool_calls SET status='completed',result=$2,index_data=$3 WHERE tool_call_id=$1 AND status!='completed'"#,
);

pub const HAS_PENDING_TOOLS: Sql<'static> = Sql::new(
    "has_pending_tools",
    r#"SELECT EXISTS(SELECT 1 FROM tool_calls WHERE run_id=?1 AND status!='completed')"#,
    r#"SELECT EXISTS(SELECT 1 FROM tool_calls WHERE run_id=$1 AND status!='completed')"#,
);

pub const PENDING_INPUT_IDS: Sql<'static> = Sql::new(
    "pending_input_ids",
    r#"SELECT message_id,message FROM inputs WHERE run_id=?1 AND applied=0 ORDER BY ordinal"#,
    r#"SELECT message_id,message FROM inputs WHERE run_id=$1 AND applied=0 ORDER BY ordinal"#,
);

pub const APPLY_RUN_INPUT: Sql<'static> = Sql::new(
    "apply_run_input",
    r#"UPDATE inputs SET applied=1 WHERE run_id=?1 AND message_id=?2"#,
    r#"UPDATE inputs SET applied=1 WHERE run_id=$1 AND message_id=$2"#,
);

pub const RETRYABLE_TURNS: Sql<'static> = Sql::new(
    "retryable_turns",
    r#"SELECT turn_id FROM turns WHERE run_id=?1 AND status='retryable' ORDER BY ordinal"#,
    r#"SELECT turn_id FROM turns WHERE run_id=$1 AND status='retryable' ORDER BY ordinal"#,
);

pub const CONTEXT_SCHEMA: Sql<'static> = Sql::new(
    "context_schema",
    r#"CREATE TABLE IF NOT EXISTS context_archives (
                run_id TEXT NOT NULL REFERENCES runs(run_id),
                context_version INTEGER NOT NULL, turn_boundary INTEGER NOT NULL, archive TEXT NOT NULL,
                PRIMARY KEY(run_id,context_version)
            );"#,
    r#"CREATE TABLE IF NOT EXISTS context_archives(run_id TEXT NOT NULL REFERENCES runs(run_id),context_version BIGINT NOT NULL,turn_boundary BIGINT NOT NULL,archive TEXT NOT NULL,PRIMARY KEY(run_id,context_version));"#,
);

pub const INSERT_CONTEXT: Sql<'static> = Sql::new(
    "insert_context",
    r#"INSERT INTO context_archives(run_id,context_version,turn_boundary,archive) VALUES (?1,?2,?3,?4)"#,
    r#"INSERT INTO context_archives(run_id,context_version,turn_boundary,archive) VALUES($1,$2,$3,$4)"#,
);

pub const SUPERSEDE_CONTEXT: Sql<'static> = Sql::new(
    "supersede_context",
    r#"UPDATE turns SET status='superseded_context' WHERE run_id=?1 AND status='retryable'"#,
    r#"UPDATE turns SET status='superseded_context' WHERE run_id=$1 AND status='retryable'"#,
);

pub const HAS_CONTEXT_SCHEMA: Sql<'static> = Sql::new(
    "has_context_schema",
    r#"SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='context_archives')"#,
    r#"SELECT EXISTS(SELECT 1 FROM information_schema.tables WHERE table_schema=current_schema() AND table_name='context_archives')"#,
);

pub const CONTEXT_ARCHIVE: Sql<'static> = Sql::new(
    "context_archive",
    r#"SELECT archive FROM context_archives WHERE run_id=?1 AND context_version=?2"#,
    r#"SELECT archive FROM context_archives WHERE run_id=$1 AND context_version=$2"#,
);

pub const USAGE_SUMMARY_RUN: Sql<'static> = Sql::new(
    "usage_summary_run",
    r#"SELECT u.attempt_id,a.status,u.input_tokens,u.output_tokens,u.total_tokens FROM attempt_usage u JOIN model_attempts a ON a.attempt_id=u.attempt_id WHERE u.run_id=?1 ORDER BY a.rowid"#,
    r#"SELECT u.attempt_id,a.status,u.input_tokens,u.output_tokens,u.total_tokens FROM attempt_usage u JOIN model_attempts a ON a.attempt_id=u.attempt_id WHERE u.run_id=$1 ORDER BY a.row_order"#,
);

pub const USAGE_SUMMARY_GROUP: Sql<'static> = Sql::new(
    "usage_summary_group",
    r#"SELECT u.attempt_id,a.status,u.input_tokens,u.output_tokens,u.total_tokens
        FROM attempt_usage u JOIN model_attempts a ON a.attempt_id=u.attempt_id
        WHERE u.attempt_id IN (
            SELECT attempt_id FROM attempt_usage
            WHERE run_id IN (SELECT run_id FROM run_budget_groups WHERE group_id=?1)
            UNION
            SELECT attempt_id FROM model_attempts
            WHERE operation_key IN (SELECT operation_key FROM model_operations WHERE budget_group_id=?1))
        ORDER BY a.rowid"#,
    r#"SELECT u.attempt_id,a.status,u.input_tokens,u.output_tokens,u.total_tokens
        FROM attempt_usage u JOIN model_attempts a ON a.attempt_id=u.attempt_id
        WHERE u.attempt_id IN (
            SELECT attempt_id FROM attempt_usage
            WHERE run_id IN (SELECT run_id FROM run_budget_groups WHERE group_id=$1)
            UNION
            SELECT attempt_id FROM model_attempts
            WHERE operation_key IN (SELECT operation_key FROM model_operations WHERE budget_group_id=$1))
        ORDER BY a.row_order"#,
);

pub const USAGE_SUMMARY_ACCOUNT: Sql<'static> = Sql::new("usage_summary_account",
    "SELECT u.attempt_id,a.status,u.input_tokens,u.output_tokens,u.total_tokens FROM attempt_usage u JOIN model_attempts a ON a.attempt_id=u.attempt_id WHERE u.run_id IN (SELECT run_id FROM runs WHERE json_extract(snapshot,'$.spec.scope.user_id')=?1) OR a.operation_key IN (SELECT operation_key FROM model_operations WHERE json_extract(request,'$.scope.user_id')=?1) ORDER BY a.rowid",
    "SELECT u.attempt_id,a.status,u.input_tokens,u.output_tokens,u.total_tokens FROM attempt_usage u JOIN model_attempts a ON a.attempt_id=u.attempt_id WHERE u.run_id IN (SELECT run_id FROM runs WHERE snapshot::jsonb#>>'{spec,scope,user_id}'=$1) OR a.operation_key IN (SELECT operation_key FROM model_operations WHERE index_data::jsonb#>>'{scope,user_id}'=$1) ORDER BY a.row_order");

pub const ACCOUNT_MODEL_REQUESTS_ACTIVE: Sql<'static> = Sql::new("account_model_requests_active",
    "SELECT COUNT(*) FROM model_attempts a LEFT JOIN turns t ON t.turn_id=a.turn_id LEFT JOIN runs r ON r.run_id=t.run_id LEFT JOIN model_operations o ON o.operation_key=a.operation_key WHERE a.status='requesting' AND (json_extract(r.snapshot,'$.spec.scope.user_id')=?1 OR json_extract(o.request,'$.scope.user_id')=?1)",
    "SELECT COUNT(*) FROM model_attempts a LEFT JOIN turns t ON t.turn_id=a.turn_id LEFT JOIN runs r ON r.run_id=t.run_id LEFT JOIN model_operations o ON o.operation_key=a.operation_key WHERE a.status='requesting' AND (r.snapshot::jsonb#>>'{spec,scope,user_id}'=$1 OR o.index_data::jsonb#>>'{scope,user_id}'=$1)");

pub const COST_SUMMARY_ACCOUNT: Sql<'static> = Sql::new("cost_summary_account",
    "SELECT a.attempt_id,a.status,m.config,c.projection FROM model_attempts a LEFT JOIN turns t ON t.turn_id=a.turn_id LEFT JOIN attempt_models m ON m.attempt_id=a.attempt_id LEFT JOIN attempt_costs c ON c.attempt_id=a.attempt_id WHERE t.run_id IN (SELECT run_id FROM runs WHERE json_extract(snapshot,'$.spec.scope.user_id')=?1) OR a.operation_key IN (SELECT operation_key FROM model_operations WHERE json_extract(request,'$.scope.user_id')=?1) ORDER BY a.rowid",
    "SELECT a.attempt_id,a.status,m.config,c.projection FROM model_attempts a LEFT JOIN turns t ON t.turn_id=a.turn_id LEFT JOIN attempt_models m ON m.attempt_id=a.attempt_id LEFT JOIN attempt_costs c ON c.attempt_id=a.attempt_id WHERE t.run_id IN (SELECT run_id FROM runs WHERE snapshot::jsonb#>>'{spec,scope,user_id}'=$1) OR a.operation_key IN (SELECT operation_key FROM model_operations WHERE index_data::jsonb#>>'{scope,user_id}'=$1) ORDER BY a.row_order");

pub const COST_SUMMARY_RUN: Sql<'static> = Sql::new(
    "cost_summary_run",
    r#"SELECT a.attempt_id,a.status,m.config,c.projection FROM model_attempts a JOIN turns t ON t.turn_id=a.turn_id LEFT JOIN attempt_models m ON m.attempt_id=a.attempt_id LEFT JOIN attempt_costs c ON c.attempt_id=a.attempt_id WHERE t.run_id=?1 ORDER BY a.rowid"#,
    r#"SELECT a.attempt_id,a.status,m.config,c.projection FROM model_attempts a JOIN turns t ON t.turn_id=a.turn_id LEFT JOIN attempt_models m ON m.attempt_id=a.attempt_id LEFT JOIN attempt_costs c ON c.attempt_id=a.attempt_id WHERE t.run_id=$1 ORDER BY a.row_order"#,
);

pub const COST_SUMMARY_GROUP: Sql<'static> = Sql::new(
    "cost_summary_group",
    r#"SELECT a.attempt_id,a.status,m.config,c.projection FROM model_attempts a
        LEFT JOIN attempt_models m ON m.attempt_id=a.attempt_id
        LEFT JOIN attempt_costs c ON c.attempt_id=a.attempt_id
        WHERE a.attempt_id IN (
            SELECT a.attempt_id FROM turns t JOIN model_attempts a ON a.turn_id=t.turn_id
            WHERE t.run_id IN (SELECT run_id FROM run_budget_groups WHERE group_id=?1)
            UNION
            SELECT attempt_id FROM model_attempts
            WHERE operation_key IN (SELECT operation_key FROM model_operations WHERE budget_group_id=?1))
        ORDER BY a.rowid"#,
    r#"SELECT a.attempt_id,a.status,m.config,c.projection FROM model_attempts a
        LEFT JOIN attempt_models m ON m.attempt_id=a.attempt_id
        LEFT JOIN attempt_costs c ON c.attempt_id=a.attempt_id
        WHERE a.attempt_id IN (
            SELECT a.attempt_id FROM turns t JOIN model_attempts a ON a.turn_id=t.turn_id
            WHERE t.run_id IN (SELECT run_id FROM run_budget_groups WHERE group_id=$1)
            UNION
            SELECT attempt_id FROM model_attempts
            WHERE operation_key IN (SELECT operation_key FROM model_operations WHERE budget_group_id=$1))
        ORDER BY a.row_order"#,
);

pub const HAS_WAITING_TOOL: Sql<'static> = Sql::new(
    "has_waiting_tool",
    r#"SELECT EXISTS(SELECT 1 FROM tool_calls WHERE run_id=?1 AND status IN ('human','external'))"#,
    r#"SELECT EXISTS(SELECT 1 FROM tool_calls WHERE run_id=$1 AND status IN ('human','external'))"#,
);

pub const HAS_OWN_JOB_RESULT: Sql<'static> = Sql::new(
    "has_own_job_result",
    r#"SELECT EXISTS(SELECT 1 FROM job_results WHERE json_extract(payload,'$.origin_run_id')=?1 AND json_extract(payload,'$.delivered_to_run_id') IS NULL)"#,
    r#"SELECT EXISTS(SELECT 1 FROM job_results WHERE index_data::jsonb->>'origin_run_id'=$1 AND index_data::jsonb->>'delivered_to_run_id' IS NULL)"#,
);

pub const EVENT_CURSOR: Sql<'static> = Sql::new(
    "event_cursor",
    r#"SELECT (SELECT COALESCE(MAX(seq),0) FROM events WHERE run_id=?1) FROM runs WHERE run_id=?1"#,
    r#"SELECT (SELECT COALESCE(MAX(seq),0) FROM events WHERE run_id=$1) FROM runs WHERE run_id=$1"#,
);

pub const TOOL_CONTEXT: Sql<'static> = Sql::new("tool_context",
    r#"SELECT snapshot->'$.spec.tools',snapshot->'$.spec.external_tools',snapshot->'$.spec.working_directory',snapshot->'$.spec.write_scope',snapshot->'$.spec.allowed_tools',snapshot->'$.spec.execution_target' FROM runs WHERE run_id=?1"#,
    r#"SELECT (snapshot::jsonb#>'{spec,tools}')::text,(snapshot::jsonb#>'{spec,external_tools}')::text,(snapshot::jsonb#>'{spec,working_directory}')::text,(snapshot::jsonb#>'{spec,write_scope}')::text,(snapshot::jsonb#>'{spec,allowed_tools}')::text,(snapshot::jsonb#>'{spec,execution_target}')::text FROM runs WHERE run_id=$1"#,
);

pub const BUDGET_SESSION_OWNER: Sql<'static> = Sql::new(
    "budget_session_owner",
    "SELECT session_id FROM budget_session_owners WHERE group_id=?1",
    "SELECT session_id FROM budget_session_owners WHERE group_id=$1",
);

pub const BIND_BUDGET_SESSION: Sql<'static> = Sql::new(
    "bind_budget_session",
    "INSERT INTO budget_session_owners(group_id,session_id) VALUES(?1,?2) ON CONFLICT(group_id) DO NOTHING",
    "INSERT INTO budget_session_owners(group_id,session_id) VALUES($1,$2) ON CONFLICT(group_id) DO NOTHING",
);

pub const UPSERT_RUN_CONTEXT: Sql<'static> = Sql::new(
    "upsert Run context component",
    "INSERT INTO run_contexts(run_id,kind,body) VALUES(?1,?2,?3) ON CONFLICT(run_id,kind) DO UPDATE SET body=excluded.body",
    "INSERT INTO run_contexts(run_id,kind,body) VALUES($1,$2,$3) ON CONFLICT(run_id,kind) DO UPDATE SET body=excluded.body",
);
