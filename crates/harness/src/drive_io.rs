//! Synchronous domain operations and full-context JSON work must not occupy the
//! async transport workers. The existing Store methods keep their transactions.
use crate::{Harness, HarnessError, Result};

#[cfg(test)]
mod persistence_tests;

impl Harness {
    pub(crate) async fn wait_for_tool_stop(&self, id: &str) -> Result<()> {
        let control = async {
            loop {
                if self.blocking_run(id, Self::control_state).await?.0 != aros_protocol::RunStatus::Running {
                    return Ok(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        };
        let shutdown = async {
            while !self.inner.shutting_down.load(std::sync::atomic::Ordering::Acquire) {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        };
        tokio::select! {
            result = control => result,
            _ = shutdown => Ok(()),
        }
    }

    /// Waiting for native work must not occupy the blocking workers used by
    /// other Runs' files, durable state and controls. Execution still owns the
    /// receipt and remote observation; only the polling timer lives here.
    pub(crate) async fn wait_execution(
        &self,
        execution_id: &str,
        duration: std::time::Duration,
    ) -> Result<aros_protocol::ExecutionReceipt> {
        use aros_protocol::ExecutionStatus;
        use std::time::Duration;

        let started = tokio::time::Instant::now();
        loop {
            let id = execution_id.to_owned();
            let receipt = self
                .blocking(move |harness| {
                    harness
                        .inner
                        .executor
                        .wait(&id, Duration::ZERO)
                        .map_err(|error| HarnessError::Execution(error.to_string()))
                })
                .await?;
            let remote = receipt.backend_id.as_deref().is_some_and(|id| id != "local");
            if receipt.status.is_terminal()
                || (!remote && receipt.status == ExecutionStatus::Unknown)
                || started.elapsed() >= duration
            {
                return Ok(receipt);
            }
            let poll = Duration::from_millis(if remote { 100 } else { 20 });
            tokio::time::sleep(poll.min(duration.saturating_sub(started.elapsed()))).await;
        }
    }

    pub(crate) async fn blocking<T, F>(&self, operation: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Harness) -> Result<T> + Send + 'static,
    {
        let harness = self.clone();
        tokio::task::spawn_blocking(move || operation(&harness))
            .await
            .map_err(|error| {
                HarnessError::Io(std::io::Error::other(format!(
                    "Run persistence worker failed: {error}"
                )))
            })?
    }

    pub(crate) async fn blocking_run<T, F>(&self, id: &str, operation: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Harness, &str) -> Result<T> + Send + 'static,
    {
        let id = id.to_owned();
        self.blocking(move |harness| operation(harness, &id)).await
    }

    pub(crate) async fn persist_received<T, R, F>(&self, id: &str, mut received: T, mut commit: F) -> Result<R>
    where
        T: Send + 'static,
        R: Send + 'static,
        F: Fn(&Harness, &str, &T) -> Result<R> + Send + 'static,
    {
        loop {
            let (result, value, operation) = self.blocking_run(id, move |harness, id| {
                let result = commit(harness, id, &received);
                Ok((result, received, commit))
            }).await?;
            match result {
                Err(error) if matches!(&error, HarnessError::Database(source) if source.is_transaction_contention()) => {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    received = value;
                    commit = operation;
                }
                result => return result,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aros_execution::LocalExecutor;
    use aros_protocol::{ModelConfig, RunSpec, RunStatus, Scope};
    use std::{sync::{mpsc, Arc}, time::Duration};

    #[tokio::test(flavor = "current_thread")]
    async fn cancelling_a_busy_store_leaves_transport_workers_available() {
        let root = tempfile::tempdir().unwrap();
        let executor = Arc::new(LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap());
        let h = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
        h.submit_run(RunSpec {
            run_id: "cancel".into(),
            scope: Scope { user_id: "owner".into(), workspace_id: "research".into(), project_id: None },
            model: ModelConfig { base_url: "http://127.0.0.1:9/v1".into(), model: "unused".into(), ..Default::default() },
            workspace_root: executor.workspace().root().to_string_lossy().into(),
            ..Default::default()
        }).unwrap();
        h.inner.store.mutate_state("cancel", |_, state| {
            state.status = RunStatus::Cancelling;
            Ok(())
        }).unwrap();

        // A database transaction on another thread remains outstanding until a
        // transport task runs. Cancellation may wait for it, never block that
        // task's async worker. The timeout only releases a broken implementation.
        let (locked, ready) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let store = h.clone();
        let transaction = std::thread::spawn(move || {
            let _guard = store.inner.store.connection.lock().unwrap();
            locked.send(()).unwrap();
            released.recv_timeout(Duration::from_secs(2)).is_ok()
        });
        ready.recv().unwrap();
        let driver = h.clone();
        let cancelled = tokio::spawn(async move { driver.settle_stopped("cancel").await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = release.send(());
        assert!(transaction.join().unwrap(), "cancellation blocked the async transport worker");
        assert_eq!(cancelled.await.unwrap().unwrap().status, RunStatus::Cancelled);
    }
}
