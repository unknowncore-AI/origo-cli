//! Model admission follows actual outstanding tool calls. The dependency hint
//! is disposable; Run/tool state and research task ownership stay unchanged.
use crate::{store::terminal, validate_id, Harness, HarnessError, Result};
use aros_protocol::*;
use aros_storage::params;
use std::collections::HashSet;

impl Harness {
    pub fn model_dependencies(&self, id: &str, request: ModelDependenciesRequest) -> Result<ModelDependenciesResult> {
        validate_id(&request.tool_call_id, "tool_call_id")?;
        let (scope, _) = self.run_identity(id)?;
        if !self.dependency_call_active(id, &request.tool_call_id)? {
            self.inner.scheduler.clear_dependencies(&scope.user_id, id, Some(&request.tool_call_id))?;
            return Ok(ModelDependenciesResult { active: false });
        }
        let mut targets = HashSet::new();
        for target in request.run_ids {
            validate_id(&target, "run_id")?;
            let (child, _) = self.run_identity(&target)?;
            if child.user_id != scope.user_id || child.workspace_id != scope.workspace_id {
                return Err(HarnessError::InvalidRequest("Model dependency belongs to a different user workspace".into()));
            }
            if target != id { targets.insert(target); }
        }
        self.inner.scheduler.model_dependencies(&scope.user_id, id, &request.tool_call_id, targets)?;
        // A completed result or pause may race this observation. Admission also
        // rechecks the surviving parents before starting a model request.
        let active = self.dependency_call_active(id, &request.tool_call_id)?;
        if !active {
            self.inner.scheduler.clear_dependencies(&scope.user_id, id, Some(&request.tool_call_id))?;
        }
        Ok(ModelDependenciesResult { active })
    }

    fn dependency_call_active(&self, id: &str, call_id: &str) -> Result<bool> {
        let state = match self.run_control_state(id) {
            Ok(state) => state,
            Err(HarnessError::NotFound(_)) => return Ok(false),
            Err(error) => return Err(error),
        };
        if terminal(&state.status) || matches!(state.status, RunStatus::Paused | RunStatus::Cancelling)
            || state.domain_status.is_some_and(|state| state != RunDomainState::Running)
        { return Ok(false); }
        let db = self.inner.store.reader()?;
        Ok(db.query_row(crate::store::queries::PENDING_DEPENDENCY_CALL, params![id, call_id], |row| row.get(0))?)
    }

    // Return false when a withdrawn demand affected this admission; the caller
    // releases the permit and rejoins the ordinary queue with the same Run.
    pub(crate) fn model_dependencies_current(&self, id: &str, user: &str) -> Result<bool> {
        let parents = self.inner.scheduler.dependency_parents(user, id)?;
        let mut current = true;
        for (parent, call) in parents {
            if !self.dependency_call_active(&parent, &call)? {
                self.inner.scheduler.clear_dependencies(user, &parent, Some(&call))?;
                current = false;
            }
        }
        Ok(current)
    }
}
