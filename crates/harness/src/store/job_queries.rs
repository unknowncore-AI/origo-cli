use aros_storage::Sql;

pub const JOB_RUN_IDENTITIES: Sql<'static> = Sql::new(
    "job_run_identities",
    r#"SELECT n.run_id,json_extract(n.snapshot,'$.spec.domain') FROM runs n WHERE json_extract(n.snapshot,'$.spec.scope.user_id')=?1 AND json_extract(n.snapshot,'$.spec.scope.workspace_id')=?2 AND json_extract(n.snapshot,'$.spec.scope.project_id') IS ?3 AND json_extract(n.snapshot,'$.spec.domain.session_id')=?4 AND (?5 IS NULL OR COALESCE(json_extract(n.snapshot,'$.spec.domain.loop_id'),json_extract(n.snapshot,'$.spec.domain.cycle_id'))=?5) AND (?6 IS NULL OR json_extract(n.snapshot,'$.spec.domain.id')=?6) AND (?7 IS NULL OR n.run_id=?7) ORDER BY n.run_id"#,
    r#"SELECT n.run_id,(n.snapshot::jsonb#>'{spec,domain}')::text FROM runs n WHERE n.snapshot::jsonb#>>'{spec,scope,user_id}'=$1 AND n.snapshot::jsonb#>>'{spec,scope,workspace_id}'=$2 AND n.snapshot::jsonb#>>'{spec,scope,project_id}' IS NOT DISTINCT FROM $3::text AND n.snapshot::jsonb#>>'{spec,domain,session_id}'=$4 AND ($5::text IS NULL OR COALESCE(n.snapshot::jsonb#>>'{spec,domain,loop_id}',n.snapshot::jsonb#>>'{spec,domain,cycle_id}')=$5) AND ($6::text IS NULL OR n.snapshot::jsonb#>>'{spec,domain,id}'=$6) AND ($7::text IS NULL OR n.run_id=$7) ORDER BY n.run_id"#,
);

pub const ADMITTED_EXECUTIONS: Sql<'static> = Sql::new(
    "admitted_executions",
    r#"SELECT t.execution_id,t.run_id FROM runs n JOIN tool_calls t ON n.run_id=t.run_id WHERE json_extract(n.snapshot,'$.spec.scope.user_id')=?1 AND json_extract(n.snapshot,'$.spec.scope.workspace_id')=?2 AND json_extract(n.snapshot,'$.spec.scope.project_id') IS ?3 AND json_extract(n.snapshot,'$.spec.domain.session_id')=?4 AND (?5 IS NULL OR COALESCE(json_extract(n.snapshot,'$.spec.domain.loop_id'),json_extract(n.snapshot,'$.spec.domain.cycle_id'))=?5) AND t.execution_id IS NOT NULL AND t.status IN ('running','uncertain') AND (?6 IS NULL OR json_extract(n.snapshot,'$.spec.domain.id')=?6) AND (?7 IS NULL OR n.run_id=?7)"#,
    r#"SELECT t.execution_id,t.run_id FROM runs n JOIN tool_calls t ON n.run_id=t.run_id WHERE n.snapshot::jsonb#>>'{spec,scope,user_id}'=$1 AND n.snapshot::jsonb#>>'{spec,scope,workspace_id}'=$2 AND n.snapshot::jsonb#>>'{spec,scope,project_id}' IS NOT DISTINCT FROM $3::text AND n.snapshot::jsonb#>>'{spec,domain,session_id}'=$4 AND ($5::text IS NULL OR COALESCE(n.snapshot::jsonb#>>'{spec,domain,loop_id}',n.snapshot::jsonb#>>'{spec,domain,cycle_id}')=$5) AND t.execution_id IS NOT NULL AND t.status IN ('running','uncertain') AND ($6::text IS NULL OR n.snapshot::jsonb#>>'{spec,domain,id}'=$6) AND ($7::text IS NULL OR n.run_id=$7)"#,
);

pub const JOB_PRODUCERS: Sql<'static> = Sql::new(
    "job_producers",
    r#"SELECT n.run_id FROM runs n WHERE json_extract(n.snapshot,'$.spec.scope.user_id')=?1 AND json_extract(n.snapshot,'$.spec.scope.workspace_id')=?2 AND json_extract(n.snapshot,'$.spec.scope.project_id') IS ?3 AND json_extract(n.snapshot,'$.spec.domain.session_id')=?4 AND (?5 IS NULL OR COALESCE(json_extract(n.snapshot,'$.spec.domain.loop_id'),json_extract(n.snapshot,'$.spec.domain.cycle_id'))=?5) AND json_extract(n.snapshot,'$.status') NOT IN ('completed','failed','cancelled') AND (?6 IS NULL OR json_extract(n.snapshot,'$.spec.domain.id')=?6) AND (?7 IS NULL OR n.run_id=?7) ORDER BY n.run_id"#,
    r#"SELECT n.run_id FROM runs n WHERE n.snapshot::jsonb#>>'{spec,scope,user_id}'=$1 AND n.snapshot::jsonb#>>'{spec,scope,workspace_id}'=$2 AND n.snapshot::jsonb#>>'{spec,scope,project_id}' IS NOT DISTINCT FROM $3::text AND n.snapshot::jsonb#>>'{spec,domain,session_id}'=$4 AND ($5::text IS NULL OR COALESCE(n.snapshot::jsonb#>>'{spec,domain,loop_id}',n.snapshot::jsonb#>>'{spec,domain,cycle_id}')=$5) AND n.snapshot::jsonb->>'status' NOT IN ('completed','failed','cancelled') AND ($6::text IS NULL OR n.snapshot::jsonb#>>'{spec,domain,id}'=$6) AND ($7::text IS NULL OR n.run_id=$7) ORDER BY n.run_id"#,
);

pub const SCOPED_JOBS: Sql<'static> = Sql::new(
    "scoped_jobs",
    r#"SELECT w.execution_id,w.run_id,w.tool_call_id,json_extract(n.snapshot,'$.spec.domain'),r.payload,EXISTS(SELECT 1 FROM inputs i WHERE i.message_id=json_extract(r.payload,'$.message_id') AND i.applied=0) FROM job_watches w JOIN runs n ON n.run_id=w.run_id LEFT JOIN job_results r ON r.execution_id=w.execution_id WHERE json_extract(n.snapshot,'$.spec.scope.user_id')=?1 AND json_extract(n.snapshot,'$.spec.scope.workspace_id')=?2 AND json_extract(n.snapshot,'$.spec.scope.project_id') IS ?3 AND json_extract(n.snapshot,'$.spec.domain.session_id')=?4 AND (?5 IS NULL OR COALESCE(json_extract(n.snapshot,'$.spec.domain.loop_id'),json_extract(n.snapshot,'$.spec.domain.cycle_id'))=?5) AND (?6=0 OR json_extract(r.payload,'$.delivered_to_run_id') IS NULL OR EXISTS(SELECT 1 FROM inputs i WHERE i.message_id=json_extract(r.payload,'$.message_id') AND i.applied=0)) AND (?7 IS NULL OR w.execution_id>?7) AND (?9 IS NULL OR json_extract(n.snapshot,'$.spec.domain.id')=?9) AND (?10 IS NULL OR n.run_id=?10) ORDER BY w.execution_id LIMIT ?8"#,
    r#"SELECT w.execution_id,w.run_id,w.tool_call_id,(n.snapshot::jsonb#>'{spec,domain}')::text,r.payload,EXISTS(SELECT 1 FROM inputs i WHERE i.message_id=r.index_data::jsonb->>'message_id' AND i.applied=0) FROM job_watches w JOIN runs n ON n.run_id=w.run_id LEFT JOIN job_results r ON r.execution_id=w.execution_id WHERE n.snapshot::jsonb#>>'{spec,scope,user_id}'=$1 AND n.snapshot::jsonb#>>'{spec,scope,workspace_id}'=$2 AND n.snapshot::jsonb#>>'{spec,scope,project_id}' IS NOT DISTINCT FROM $3::text AND n.snapshot::jsonb#>>'{spec,domain,session_id}'=$4 AND ($5::text IS NULL OR COALESCE(n.snapshot::jsonb#>>'{spec,domain,loop_id}',n.snapshot::jsonb#>>'{spec,domain,cycle_id}')=$5) AND ($6=0 OR r.index_data::jsonb->>'delivered_to_run_id' IS NULL OR EXISTS(SELECT 1 FROM inputs i WHERE i.message_id=r.index_data::jsonb->>'message_id' AND i.applied=0)) AND ($7::text IS NULL OR w.execution_id>$7) AND ($9::text IS NULL OR n.snapshot::jsonb#>>'{spec,domain,id}'=$9) AND ($10::text IS NULL OR n.run_id=$10) ORDER BY w.execution_id LIMIT $8"#,
);

pub const SCOPED_JOB_EXECUTIONS: Sql<'static> = Sql::new(
    "scoped_job_executions",
    r#"WITH owned AS (SELECT n.run_id FROM runs n WHERE json_extract(n.snapshot,'$.spec.scope.user_id')=?1 AND json_extract(n.snapshot,'$.spec.scope.workspace_id')=?2 AND json_extract(n.snapshot,'$.spec.scope.project_id') IS ?3 AND json_extract(n.snapshot,'$.spec.domain.session_id')=?4 AND (?5 IS NULL OR COALESCE(json_extract(n.snapshot,'$.spec.domain.loop_id'),json_extract(n.snapshot,'$.spec.domain.cycle_id'))=?5) AND (?6 IS NULL OR n.run_id=?6)
        AND (?7=0 OR COALESCE(json_extract(n.snapshot,'$.spec.domain.kind'),'')!='observer' OR json_extract(n.snapshot,'$.spec.domain.follow_session_control')=1))
        SELECT run_id,NULL AS execution_id FROM owned
        UNION ALL SELECT w.run_id,w.execution_id FROM owned JOIN job_watches w ON w.run_id=owned.run_id
            WHERE ?7=0 OR NOT EXISTS(SELECT 1 FROM job_results r WHERE r.execution_id=w.execution_id)
        UNION ALL SELECT t.run_id,t.execution_id FROM owned JOIN tool_calls t ON t.run_id=owned.run_id
            WHERE t.execution_id IS NOT NULL AND (?7=0 OR t.status IN ('running','uncertain'))"#,
    r#"WITH owned AS (SELECT n.run_id FROM runs n WHERE n.snapshot::jsonb#>>'{spec,scope,user_id}'=$1 AND n.snapshot::jsonb#>>'{spec,scope,workspace_id}'=$2 AND n.snapshot::jsonb#>>'{spec,scope,project_id}' IS NOT DISTINCT FROM $3::text AND n.snapshot::jsonb#>>'{spec,domain,session_id}'=$4 AND ($5::text IS NULL OR COALESCE(n.snapshot::jsonb#>>'{spec,domain,loop_id}',n.snapshot::jsonb#>>'{spec,domain,cycle_id}')=$5) AND ($6::text IS NULL OR n.run_id=$6)
        AND ($7=0 OR COALESCE(n.snapshot::jsonb#>>'{spec,domain,kind}','')<>'observer' OR n.snapshot::jsonb#>>'{spec,domain,follow_session_control}'='true'))
        SELECT run_id,NULL AS execution_id FROM owned
        UNION ALL SELECT w.run_id,w.execution_id FROM owned JOIN job_watches w ON w.run_id=owned.run_id
            WHERE $7=0 OR NOT EXISTS(SELECT 1 FROM job_results r WHERE r.execution_id=w.execution_id)
        UNION ALL SELECT t.run_id,t.execution_id FROM owned JOIN tool_calls t ON t.run_id=owned.run_id
            WHERE t.execution_id IS NOT NULL AND ($7=0 OR t.status IN ('running','uncertain'))"#,
);

pub const SCOPED_JOB_INBOX: Sql<'static> = Sql::new(
    "scoped_job_inbox",
    r#"SELECT r.payload FROM job_results r JOIN job_watches w ON w.execution_id=r.execution_id JOIN runs n ON n.run_id=w.run_id WHERE json_extract(n.snapshot,'$.spec.scope.user_id')=?1 AND json_extract(n.snapshot,'$.spec.scope.workspace_id')=?2 AND json_extract(n.snapshot,'$.spec.scope.project_id') IS ?3 AND json_extract(n.snapshot,'$.spec.domain.session_id')=?4 AND (?5 IS NULL OR COALESCE(json_extract(n.snapshot,'$.spec.domain.loop_id'),json_extract(n.snapshot,'$.spec.domain.cycle_id'))=?5) AND r.sequence>?6 AND json_extract(r.payload,'$.delivered_to_run_id') IS NULL ORDER BY r.sequence LIMIT ?7"#,
    r#"SELECT r.payload FROM job_results r JOIN job_watches w ON w.execution_id=r.execution_id JOIN runs n ON n.run_id=w.run_id WHERE n.snapshot::jsonb#>>'{spec,scope,user_id}'=$1 AND n.snapshot::jsonb#>>'{spec,scope,workspace_id}'=$2 AND n.snapshot::jsonb#>>'{spec,scope,project_id}' IS NOT DISTINCT FROM $3::text AND n.snapshot::jsonb#>>'{spec,domain,session_id}'=$4 AND ($5::text IS NULL OR COALESCE(n.snapshot::jsonb#>>'{spec,domain,loop_id}',n.snapshot::jsonb#>>'{spec,domain,cycle_id}')=$5) AND r.sequence>$6 AND r.index_data::jsonb->>'delivered_to_run_id' IS NULL ORDER BY r.sequence LIMIT $7"#,
);
