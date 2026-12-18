//! The research owner chooses a working context size independently of a model's
//! actual capacity. Updating it preserves execution and the current transcript.
use crate::{
    check_revision, existing_command, record_command, store::emit, validate_id, Harness,
    HarnessError, Result,
};
use aros_protocol::{ContextPolicyUpdateRequest, RunContextPolicy, RunEventKind, RunSnapshot};
use serde_json::json;

pub(crate) fn validate(policy: Option<&RunContextPolicy>) -> Result<()> {
    if policy.is_some_and(|policy| policy.target_input_tokens == 0) {
        return Err(HarnessError::InvalidRequest(
            "working context target_input_tokens must be positive".into(),
        ));
    }
    Ok(())
}

impl Harness {
    pub fn update_context_policy_command(
        &self,
        id: &str,
        request: ContextPolicyUpdateRequest,
    ) -> Result<RunSnapshot> {
        validate_id(&request.command_id, "command_id")?;
        validate(request.context_policy.as_ref())?;
        let value = json!({"op":"update_context_policy", "run_id":id, "request":request});
        self.inner.store.mutate(id, |tx, snapshot| {
            if let Some(receipt) = existing_command(tx, &request.command_id, &value)? { return Ok(receipt); }
            check_revision(snapshot, request.expected_revision)?;
            snapshot.spec.context_policy = request.context_policy.clone();
            emit(tx, snapshot, RunEventKind::ContextPolicyChanged,
                json!({"context_policy":snapshot.spec.context_policy,"command_id":request.command_id}))?;
            record_command(tx, &request.command_id, &value, snapshot)?;
            Ok(snapshot.clone())
        })
    }
}
