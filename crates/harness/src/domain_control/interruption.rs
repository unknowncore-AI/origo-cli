use super::*;
use crate::store::queries;
use aros_storage::Sql;
use std::collections::HashMap;

const DOMAIN_STATES: Sql<'static> = Sql::new(
    "domain control page",
    "SELECT domain_key,state,revision,interruption FROM run_domains WHERE domain_key IN (SELECT value FROM json_each(?1))",
    "SELECT domain_key,state,revision,interruption FROM run_domains WHERE domain_key IN (SELECT value FROM jsonb_array_elements_text($1::jsonb))",
);

pub(super) fn read(
    db: &Connection,
    scope: &Scope,
    session_id: &str,
) -> Result<RunDomainControlState> {
    let row: Option<(String, u64, Option<String>)> = db
        .query_row(
            queries::DOMAIN_CONTROL_STATE,
            [key(scope, session_id)],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    projection(scope, session_id, row)
}

fn projection(
    scope: &Scope,
    session_id: &str,
    row: Option<(String, u64, Option<String>)>,
) -> Result<RunDomainControlState> {
    let (state, revision, interruption) = row.unwrap_or_else(|| ("running".into(), 0, None));
    Ok(RunDomainControlState {
        scope: scope.clone(),
        session_id: session_id.into(),
        state: serde_json::from_value(json!(state))?,
        revision,
        interruption: interruption
            .map(|value| serde_json::from_str(&value))
            .transpose()?,
    })
}

pub(super) fn register(
    tx: &Transaction<'_>,
    scope: &Scope,
    session_id: &str,
    interruption: &RunDomainInterruption,
) -> Result<bool> {
    Ok(tx.execute(
        queries::REGISTER_DOMAIN_INTERRUPTION,
        params![key(scope, session_id), serde_json::to_string(interruption)?],
    )? != 0)
}

impl Harness {
    pub fn domain_control_states(
        &self,
        domains: &[(Scope, String)],
    ) -> Result<Vec<RunDomainControlState>> {
        if domains.len() > 1000 {
            return Err(HarnessError::InvalidRequest("At most 1000 Session domains may be read at once".into()));
        }
        if domains.is_empty() {
            return Ok(Vec::new());
        }
        let mut keys = Vec::with_capacity(domains.len());
        for (scope, session_id) in domains {
            super::super::validate_id(session_id, "session_id")?;
            if scope.user_id.is_empty() || scope.workspace_id.is_empty() {
                return Err(HarnessError::InvalidRequest("Domain scope requires user and workspace".into()));
            }
            keys.push(key(scope, session_id));
        }
        let db = self.inner.store.reader()?;
        let mut states = HashMap::new();
        for row in db.query(DOMAIN_STATES, [serde_json::to_string(&keys)?])? {
            states.insert(row.get::<_, String>(0)?, (row.get::<_, String>(1)?, row.get::<_, u64>(2)?,
                                                    row.get::<_, Option<String>>(3)?));
        }
        domains.iter().zip(keys).map(|((scope, session_id), key)| {
            projection(scope, session_id, states.get(&key).cloned())
        }).collect()
    }

    pub fn domain_control_state(
        &self,
        scope: &Scope,
        session_id: &str,
    ) -> Result<RunDomainControlState> {
        super::super::validate_id(session_id, "session_id")?;
        if scope.user_id.is_empty() || scope.workspace_id.is_empty() {
            return Err(HarnessError::InvalidRequest(
                "Domain scope requires user and workspace".into(),
            ));
        }
        let db = self.inner.store.reader()?;
        read(&db, scope, session_id)
    }

    pub fn interrupt_domain(
        &self,
        request: RunDomainInterruptionRequest,
    ) -> Result<RunDomainControlState> {
        super::super::validate_id(&request.command_id, "command_id")?;
        super::super::validate_id(&request.session_id, "session_id")?;
        if request.scope.user_id.is_empty() || request.scope.workspace_id.is_empty() {
            return Err(HarnessError::InvalidRequest(
                "Domain scope requires user and workspace".into(),
            ));
        }
        let encoded = serde_json::to_string(&request)?;
        let mut db = self
            .inner
            .store
            .connection
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?;
        let tx = db.transaction()?;
        if let Some((prior, response)) = tx
            .query_row(queries::DOMAIN_COMMAND, [&request.command_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .optional()?
        {
            if prior != encoded {
                return Err(HarnessError::Conflict(
                    "Domain command_id belongs to another request".into(),
                ));
            }
            return Ok(serde_json::from_str(&response)?);
        }
        let current = read(&tx, &request.scope, &request.session_id)?;
        if super::restart::retired_registration(&request) {
            tx.execute(
                queries::INSERT_DOMAIN_COMMAND,
                params![request.command_id, encoded, serde_json::to_string(&current)?],
            )?;
            tx.commit()?;
            return Ok(current);
        }
        if current.revision != request.expected_revision {
            return Err(HarnessError::Conflict(
                "Session execution domain revision changed".into(),
            ));
        }
        match &request.interruption.source {
            RunDomainInterruptionSource::Run { run_id, event_seq } => {
                let (scope, domain): (String, String) =
                    tx.query_row(queries::RUN_IDENTITY, [run_id], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })?;
                let scope: Scope = serde_json::from_str(&scope)?;
                let domain: DomainRef = serde_json::from_str(&domain)?;
                let exists: bool = tx.query_row(
                    Sql::new(
                        "interruption source event",
                        "SELECT EXISTS(SELECT 1 FROM events WHERE run_id=?1 AND seq=?2)",
                        "SELECT EXISTS(SELECT 1 FROM events WHERE run_id=$1 AND seq=$2)",
                    ),
                    params![run_id, event_seq],
                    |row| row.get(0),
                )?;
                if scope.user_id != request.scope.user_id
                    || scope.workspace_id != request.scope.workspace_id
                    || domain.session_id.as_deref() != Some(&request.session_id)
                    || !exists
                {
                    return Err(HarnessError::InvalidRequest(
                        "Interruption source does not belong to this Session".into(),
                    ));
                }
            }
            RunDomainInterruptionSource::Session {
                session_id,
                event_seq,
            } => {
                // Research validates its own durable Session event before submitting.
                if session_id != &request.session_id || *event_seq == 0 {
                    return Err(HarnessError::InvalidRequest(
                        "Interruption source requires this Session event".into(),
                    ));
                }
            }
        }
        register(
            &tx,
            &request.scope,
            &request.session_id,
            &request.interruption,
        )?;
        let result = read(&tx, &request.scope, &request.session_id)?;
        tx.execute(
            queries::INSERT_DOMAIN_COMMAND,
            params![request.command_id, encoded, serde_json::to_string(&result)?,],
        )?;
        tx.commit()?;
        drop(db);
        self.inner.store.notify_state_change()?;
        Ok(result)
    }
}
