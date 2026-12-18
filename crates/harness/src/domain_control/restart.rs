use super::*;
use crate::store::queries;
use aros_storage::Sql;

const RESTART_DOMAINS: Sql<'static> = Sql::new(
    "automatic restart interruptions",
    "SELECT domain_key,interruption FROM run_domains WHERE json_extract(interruption,'$.code') IN ('runtime_interrupted','research_process_restart')",
    "SELECT domain_key,interruption FROM run_domains WHERE interruption::jsonb->>'code' IN ('runtime_interrupted','research_process_restart')",
);

const RESTART_COMMANDS: Sql<'static> = Sql::new(
    "restart interruption commands",
    "SELECT request FROM run_domain_commands WHERE json_extract(request,'$.interruption.code') IN ('runtime_interrupted','research_process_restart')",
    "SELECT request FROM run_domain_commands WHERE request::jsonb#>>'{interruption,code}' IN ('runtime_interrupted','research_process_restart')",
);

pub(super) fn retired_registration(request: &RunDomainInterruptionRequest) -> bool {
    let RunDomainInterruptionSource::Session {
        session_id,
        event_seq,
    } = &request.interruption.source
    else {
        return false;
    };
    request.interruption.code == "research_process_restart"
        && request.interruption.message.is_none()
        && session_id == &request.session_id
        && *event_seq > 0
        && request.command_id == format!("session-interruption:{session_id}:{event_seq}")
}

fn automatic_interruption(
    tx: &Transaction<'_>,
    domain_key: &str,
    interruption: &RunDomainInterruption,
    commands: &[RunDomainInterruptionRequest],
) -> Result<bool> {
    let matching = commands.iter().find(|request| {
        key(&request.scope, &request.session_id) == domain_key
            && request.interruption == *interruption
    });
    match &interruption.source {
        RunDomainInterruptionSource::Session { .. } => {
            Ok(matching.is_some_and(retired_registration))
        }
        RunDomainInterruptionSource::Run { run_id, event_seq }
            if interruption.code == "runtime_interrupted" && matching.is_none() =>
        {
            let identity: Option<(String, String)> = tx
                .query_row(queries::RUN_IDENTITY, [run_id], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .optional()?;
            let Some((scope, domain)) = identity else {
                return Ok(false);
            };
            let scope: Scope = serde_json::from_str(&scope)?;
            let domain: DomainRef = serde_json::from_str(&domain)?;
            if domain.kind == DomainKind::Observer
                || !domain
                    .session_id
                    .as_deref()
                    .is_some_and(|session| key(&scope, session) == domain_key)
            {
                return Ok(false);
            }
            let event: Option<String> = tx
                .query_row(
                    Sql::new(
                        "restart source event",
                        "SELECT event FROM events WHERE run_id=?1 AND seq=?2",
                        "SELECT event FROM events WHERE run_id=$1 AND seq=$2",
                    ),
                    params![run_id, event_seq],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(event) = event else { return Ok(false) };
            let event: RunEvent = serde_json::from_str(&event)?;
            Ok(event.kind == RunEventKind::StatusChanged
                && (matches!(
                    event.data["reason"].as_str(),
                    Some("recovery" | "runtime_interrupted")
                ) || matches!(
                    event.data["error"]["code"].as_str(),
                    Some("model_recovery" | "uncertain_tool")
                )))
        }
        _ => Ok(false),
    }
}

impl Harness {
    pub(crate) fn recover_restart_domains(&self) -> Result<()> {
        let mut db = self
            .inner
            .store
            .connection
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?;
        let tx = db.transaction()?;
        let domains = tx.query(RESTART_DOMAINS, [])?;
        if domains.is_empty() {
            return Ok(());
        }
        let commands = tx
            .query(RESTART_COMMANDS, [])?
            .into_iter()
            .map(|row| {
                let request: String = row.get(0)?;
                Ok(serde_json::from_str(&request)?)
            })
            .collect::<Result<Vec<RunDomainInterruptionRequest>>>()?;
        for row in domains {
            let domain_key: String = row.get(0)?;
            let interruption: String = row.get(1)?;
            let interruption: RunDomainInterruption = serde_json::from_str(&interruption)?;
            if !automatic_interruption(&tx, &domain_key, &interruption, &commands)? {
                continue;
            }
            let [user, workspace, session]: [String; 3] = serde_json::from_str(&domain_key)?;
            tx.execute(Sql::new(
                "retire automatic restart interruption",
                "UPDATE run_domains SET interruption=NULL,revision=revision+1 WHERE domain_key=?1",
                "UPDATE run_domains SET interruption=NULL,revision=revision+1 WHERE domain_key=$1",
            ), [&domain_key])?;
            for row in tx.query(queries::DOMAIN_RUNS, params![user, workspace, session])? {
                let id: String = row.get(0)?;
                let mut snapshot = get_state(&tx, &id)?;
                if snapshot.status != RunStatus::Waiting
                    || snapshot.waiting_reason.as_deref() != Some("recovery_confirmation")
                {
                    continue;
                }
                let uncertain: bool =
                    tx.query_row(queries::HAS_UNCERTAIN_TOOL, [&id], |row| row.get(0))?;
                snapshot.status = if uncertain {
                    RunStatus::Waiting
                } else {
                    RunStatus::Ready
                };
                snapshot.waiting_reason = uncertain.then(|| "uncertain_tool".into());
                if snapshot
                    .error
                    .as_ref()
                    .is_some_and(|error| error.code == "model_recovery")
                {
                    snapshot.error = None;
                }
                emit(
                    &tx,
                    &mut snapshot,
                    RunEventKind::StatusChanged,
                    json!({"reason":"runtime_recovered"}),
                )?;
                enforce(&tx, &mut snapshot)?;
                save_state(&tx, &snapshot)?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}
