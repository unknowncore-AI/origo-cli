use aros_storage::Sql;

pub const SCHEMA: Sql<'static> = Sql::new("import_schema",
    "CREATE TABLE IF NOT EXISTS run_imports(source_id TEXT PRIMARY KEY,source_sha256 TEXT NOT NULL,run_id TEXT NOT NULL UNIQUE REFERENCES runs(run_id),payload TEXT NOT NULL,snapshot TEXT NOT NULL);
     CREATE TABLE IF NOT EXISTS imported_attempt_usage(attempt_id TEXT PRIMARY KEY,run_id TEXT NOT NULL REFERENCES runs(run_id),source_id TEXT NOT NULL,source_attempt_id TEXT NOT NULL,status TEXT NOT NULL,input_tokens INTEGER,output_tokens INTEGER,total_tokens INTEGER,payload TEXT NOT NULL,projection TEXT NOT NULL,UNIQUE(source_id,source_attempt_id));
     CREATE INDEX IF NOT EXISTS imported_usage_by_run ON imported_attempt_usage(run_id);",
    "CREATE TABLE IF NOT EXISTS run_imports(source_id TEXT PRIMARY KEY,source_sha256 TEXT NOT NULL,run_id TEXT NOT NULL UNIQUE REFERENCES runs(run_id),payload TEXT NOT NULL,snapshot TEXT NOT NULL);
     CREATE TABLE IF NOT EXISTS imported_attempt_usage(attempt_id TEXT PRIMARY KEY,run_id TEXT NOT NULL REFERENCES runs(run_id),source_id TEXT NOT NULL,source_attempt_id TEXT NOT NULL,status TEXT NOT NULL,input_tokens BIGINT,output_tokens BIGINT,total_tokens BIGINT,payload TEXT NOT NULL,projection TEXT NOT NULL,UNIQUE(source_id,source_attempt_id));
     CREATE INDEX IF NOT EXISTS imported_usage_by_run ON imported_attempt_usage(run_id);",
);
pub const SOURCE: Sql<'static> = Sql::new(
    "import_source",
    "SELECT payload,snapshot FROM run_imports WHERE source_id=?1",
    "SELECT payload,snapshot FROM run_imports WHERE source_id=$1",
);
pub const INSERT_SOURCE: Sql<'static> = Sql::new("import_insert_source",
    "INSERT INTO run_imports(source_id,source_sha256,run_id,payload,snapshot) VALUES(?1,?2,?3,?4,?5)",
    "INSERT INTO run_imports(source_id,source_sha256,run_id,payload,snapshot) VALUES($1,$2,$3,$4,$5)");
pub const INSERT_TURN: Sql<'static> = Sql::new("import_insert_turn",
    "INSERT INTO turns(turn_id,run_id,ordinal,status,request,response) VALUES(?1,?2,?3,'responded',?4,?5)",
    "INSERT INTO turns(turn_id,run_id,ordinal,status,request,response) VALUES($1,$2,$3,'responded',$4,$5)");
pub const INSERT_ATTEMPT: Sql<'static> = Sql::new("import_insert_attempt",
    "INSERT INTO model_attempts(attempt_id,turn_id,status,started_at,finished_at,request,response,error) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
    "INSERT INTO model_attempts(attempt_id,turn_id,status,started_at,finished_at,request,response,error) VALUES($1,$2,$3,$4,$5,$6,$7,$8)");
pub const INSERT_USAGE: Sql<'static> = Sql::new("import_insert_usage",
    "INSERT INTO attempt_usage(attempt_id,run_id,input_tokens,output_tokens,total_tokens,usage_source) VALUES(?1,?2,?3,?4,?5,'imported')",
    "INSERT INTO attempt_usage(attempt_id,run_id,input_tokens,output_tokens,total_tokens,usage_source) VALUES($1,$2,$3,$4,$5,'imported')");
pub const INSERT_UNATTRIBUTED: Sql<'static> = Sql::new("import_insert_unattributed",
    "INSERT INTO imported_attempt_usage(attempt_id,run_id,source_id,source_attempt_id,status,input_tokens,output_tokens,total_tokens,payload,projection) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
    "INSERT INTO imported_attempt_usage(attempt_id,run_id,source_id,source_attempt_id,status,input_tokens,output_tokens,total_tokens,payload,projection) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)");
pub const INSERT_TOOL: Sql<'static> = Sql::new("import_insert_tool",
    "INSERT INTO tool_calls(tool_call_id,run_id,turn_id,position,call,status,result,index_data) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
    "INSERT INTO tool_calls(tool_call_id,run_id,turn_id,position,call,status,result,index_data) VALUES($1,$2,$3,$4,$5,$6,$7,$8)");
pub const INSERT_INPUT: Sql<'static> = Sql::new(
    "import_insert_input",
    "INSERT INTO inputs(message_id,run_id,message,applied,ordinal) VALUES(?1,?2,?3,?4,?5)",
    "INSERT INTO inputs(message_id,run_id,message,applied,ordinal) VALUES($1,$2,$3,$4,$5)",
);
pub const USAGE_RUN: Sql<'static> = Sql::new("import_usage_run",
    "SELECT attempt_id,status,input_tokens,output_tokens,total_tokens FROM imported_attempt_usage WHERE run_id=?1 ORDER BY attempt_id",
    "SELECT attempt_id,status,input_tokens,output_tokens,total_tokens FROM imported_attempt_usage WHERE run_id=$1 ORDER BY attempt_id");
pub const USAGE_GROUP: Sql<'static> = Sql::new("import_usage_group",
    "SELECT attempt_id,status,input_tokens,output_tokens,total_tokens FROM imported_attempt_usage WHERE run_id IN (SELECT run_id FROM run_budget_groups WHERE group_id=?1) ORDER BY attempt_id",
    "SELECT attempt_id,status,input_tokens,output_tokens,total_tokens FROM imported_attempt_usage WHERE run_id IN (SELECT run_id FROM run_budget_groups WHERE group_id=$1) ORDER BY attempt_id");
pub const COST_RUN: Sql<'static> = Sql::new("import_cost_run",
    "SELECT attempt_id,status,NULL,projection FROM imported_attempt_usage WHERE run_id=?1 ORDER BY attempt_id",
    "SELECT attempt_id,status,NULL::text,projection FROM imported_attempt_usage WHERE run_id=$1 ORDER BY attempt_id");
pub const COST_GROUP: Sql<'static> = Sql::new("import_cost_group",
    "SELECT attempt_id,status,NULL,projection FROM imported_attempt_usage WHERE run_id IN (SELECT run_id FROM run_budget_groups WHERE group_id=?1) ORDER BY attempt_id",
    "SELECT attempt_id,status,NULL::text,projection FROM imported_attempt_usage WHERE run_id IN (SELECT run_id FROM run_budget_groups WHERE group_id=$1) ORDER BY attempt_id");

pub const USAGE_ACCOUNT: Sql<'static> = Sql::new("import_usage_account",
    "SELECT attempt_id,status,input_tokens,output_tokens,total_tokens FROM imported_attempt_usage WHERE run_id IN (SELECT run_id FROM runs WHERE json_extract(snapshot,'$.spec.scope.user_id')=?1) ORDER BY attempt_id",
    "SELECT attempt_id,status,input_tokens,output_tokens,total_tokens FROM imported_attempt_usage WHERE run_id IN (SELECT run_id FROM runs WHERE snapshot::jsonb#>>'{spec,scope,user_id}'=$1) ORDER BY attempt_id");
pub const COST_ACCOUNT: Sql<'static> = Sql::new("import_cost_account",
    "SELECT attempt_id,status,NULL,projection FROM imported_attempt_usage WHERE run_id IN (SELECT run_id FROM runs WHERE json_extract(snapshot,'$.spec.scope.user_id')=?1) ORDER BY attempt_id",
    "SELECT attempt_id,status,NULL::text,projection FROM imported_attempt_usage WHERE run_id IN (SELECT run_id FROM runs WHERE snapshot::jsonb#>>'{spec,scope,user_id}'=$1) ORDER BY attempt_id");
