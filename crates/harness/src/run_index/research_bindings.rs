//! Research owns these identities; this table projects their legacy Runs in the
//! directory without rewriting the frozen submission or any execution state.
use super::*;
use std::collections::HashMap;

const EXISTING: Sql<'static> = Sql::new("research Run directory bindings",
    "SELECT json_extract(j.value,'$.run_id'),json_extract(r.snapshot,'$.spec.scope'),\
        COALESCE(json_extract(r.snapshot,'$.spec.domain.kind'),'standalone'),b.owner \
        FROM json_each(?1) j LEFT JOIN runs r ON r.run_id=json_extract(j.value,'$.run_id') \
        LEFT JOIN research_run_bindings b ON b.run_id=r.run_id",
    "SELECT j.value->>'run_id',(r.snapshot::jsonb#>'{spec,scope}')::text,\
        COALESCE(r.snapshot::jsonb#>>'{spec,domain,kind}','standalone'),b.owner \
        FROM jsonb_array_elements($1::jsonb) j(value) LEFT JOIN runs r ON r.run_id=j.value->>'run_id' \
        LEFT JOIN research_run_bindings b ON b.run_id=r.run_id");
const REGISTER: Sql<'static> = Sql::new("register research Run directory bindings",
    "INSERT INTO research_run_bindings(run_id,owner) \
        SELECT r.run_id,json_extract(j.value,'$.owner') FROM json_each(?1) j \
        JOIN runs r ON r.run_id=json_extract(j.value,'$.run_id') WHERE true ON CONFLICT(run_id) DO NOTHING",
    "INSERT INTO research_run_bindings(run_id,owner) \
        SELECT r.run_id,j.value->>'owner' FROM jsonb_array_elements($1::jsonb) j(value) \
        JOIN runs r ON r.run_id=j.value->>'run_id' WHERE true ON CONFLICT(run_id) DO NOTHING");

impl Harness {
    /// Register exact ownership from a research domain's persistent bindings.
    /// The same scope/owner may be replayed; reserved but absent Runs are reported
    /// as missing so their owner can retry after its original create is accepted.
    pub fn register_research_runs(
        &self,
        request: ResearchRunBindingsRequest,
    ) -> Result<ResearchRunBindingsReceipt> {
        let mut unique = HashMap::new();
        let mut bindings = Vec::new();
        for binding in request.bindings {
            if binding.run_id.trim().is_empty() || binding.owner.trim().is_empty() {
                return Err(HarnessError::InvalidRequest(
                    "Research Run and owner identities must be nonempty".into(),
                ));
            }
            if let Some(previous) = unique.insert(binding.run_id.clone(), binding.clone()) {
                if previous != binding {
                    return Err(HarnessError::Conflict(
                        "A Run has conflicting research ownership in this request".into(),
                    ));
                }
            } else {
                bindings.push(binding);
            }
        }
        let mut result = ResearchRunBindingsReceipt::default();
        if bindings.is_empty() {
            return Ok(result);
        }
        let body = serde_json::to_string(&bindings)?;
        let mut connection = self
            .inner
            .store
            .connection
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?;
        let transaction = connection.transaction()?;
        for row in transaction.query(EXISTING, [&body])? {
            let id: String = row.get(0)?;
            let binding = &unique[&id];
            let Some(scope) = row.get::<_, Option<String>>(1)? else {
                result.missing.push(id);
                continue;
            };
            if serde_json::from_str::<Scope>(&scope)? != binding.scope {
                return Err(HarnessError::Conflict(
                    "Research ownership does not match the Run's original scope".into(),
                ));
            }
            let kind: String = row.get(2)?;
            if !matches!(kind.as_str(), "standalone" | "research_task") {
                return Err(HarnessError::Conflict(
                    "The Run already belongs to a different domain kind".into(),
                ));
            }
            if row
                .get::<_, Option<String>>(3)?
                .is_some_and(|owner| owner != binding.owner)
            {
                return Err(HarnessError::Conflict(
                    "The Run already has a different research owner".into(),
                ));
            }
            result.registered.push(id);
        }
        transaction.execute(REGISTER, [&body])?;
        transaction.commit()?;
        Ok(result)
    }
}
