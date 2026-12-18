use super::*;

impl Harness {
    pub fn prepare_owned_execution(
        &self,
        request: ExecutionRequest,
        terminal: Option<TerminalSize>,
    ) -> Result<aros_execution::PreparedExecution> {
        self.prepare_owned_execution_using(&self.inner.executor, request, terminal)
    }

    pub fn prepare_owned_execution_using(
        &self,
        executor: &aros_execution::LocalExecutor,
        mut request: ExecutionRequest,
        terminal: Option<TerminalSize>,
    ) -> Result<aros_execution::PreparedExecution> {
        if executor.workspace().root() != self.inner.executor.workspace().root()
            || executor.identity().map_err(execution)?
                != self.inner.executor.identity().map_err(execution)?
        {
            return Err(HarnessError::InvalidRequest(
                "Execution belongs to a different workspace owner".into(),
            ));
        }
        let Some(run) = request.run_id.clone() else {
            if executor
                .receipt_snapshot(&request.execution_id)
                .map_err(execution)?
                .is_none()
            {
            }
            return match terminal {
                Some(size) => executor.prepare_terminal(TerminalRequest {
                    execution: request,
                    size,
                }),
                None => executor.prepare_background(request),
            }
            .map_err(execution);
        };
        self.inner.store.mutate_state(&run, |tx, state| {
            let accepted = executor
                .receipt_snapshot(&request.execution_id)
                .map_err(execution)?
                .is_some();
            if !accepted {
            }
            let external = if !accepted && state.status == RunStatus::Waiting {
                match request.tool_call_id.as_deref() {
                    Some(call) => tx
                        .query_row(
                            crate::store::queries::DISPATCH_TOOL_STATE,
                            params![run, call],
                            |row| row.get::<_, String>(0),
                        )
                        .optional()?
                        .is_some_and(|status| status == "external"),
                    None => false,
                }
            } else {
                false
            };
            if !accepted
                && ((!matches!(state.status, RunStatus::Ready | RunStatus::Running) && !external)
                    || crate::domain_control::blocked(tx, &state.spec)?
                    || state
                        .finalization
                        .as_ref()
                        .is_some_and(|state| state.stage == RunFinalizationStage::Finalizing))
            {
                return Err(HarnessError::Conflict(
                    "The originating Run has closed execution admission".into(),
                ));
            }
            if state.spec.write_scope.is_some() {
                request.write_scope = state.spec.write_scope.clone();
            }
            let id = request.execution_id.clone();
            let io = if terminal.is_some() {
                "terminal"
            } else {
                "background"
            };
            let prepared = match terminal {
                Some(size) => executor.prepare_terminal(TerminalRequest {
                    execution: request,
                    size,
                }),
                None => executor.prepare_background(request),
            }
            .map_err(execution)?;
            if prepared.is_new() {
                crate::store::emit(
                    tx,
                    state,
                    RunEventKind::ExecutionAdmitted,
                    serde_json::json!({"execution_id":id,"origin":"native_api","io":io}),
                )?;
            }
            Ok(prepared)
        })
    }
}
