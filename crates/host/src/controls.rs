use crate::{agent_loops::AgentLoopService, schedules::ScheduleService, Host};
use aros_control::{AgentLoopStore, ScheduleStore};
use aros_protocol::Scope;
use std::{
    path::Path,
    sync::{Arc, Mutex},
};
use tokio::{sync::watch, task::JoinHandle};

pub use aros_control::LoopProfile;

pub(crate) struct Controls {
    schedules: ScheduleService,
    loops: AgentLoopService,
    workers: Mutex<Option<Vec<JoinHandle<()>>>>,
}

impl Controls {
    pub fn owner(&self) -> &Scope {
        self.schedules.store.owner()
    }

    pub fn router(&self) -> axum::Router {
        self.schedules
            .clone()
            .router()
            .merge(self.loops.clone().router())
    }

    pub fn start(&self, shutdown: watch::Receiver<bool>) {
        let mut workers = self.workers.lock().unwrap();
        if workers.is_none() {
            *workers = Some(vec![
                self.schedules.clone().spawn(shutdown.clone()),
                self.loops.clone().spawn(shutdown),
            ]);
        }
    }

    async fn join(&self) -> Result<(), String> {
        let workers = self.workers.lock().unwrap().take().unwrap_or_default();
        let mut result = Ok(());
        for worker in workers {
            result = result.and(worker.await.map_err(|error| error.to_string()));
        }
        result
    }
}

impl Host {
    /// Bind persistent scheduling and external CLI conversations to the configured
    /// owner. Their Host clone has no Controls, so service references cannot agent_loop.
    pub fn with_controls(
        self,
        path: impl AsRef<Path>,
        owner: Scope,
        profiles: Vec<LoopProfile>,
    ) -> aros_control::Result<Self> {
        self.with_controls_storage(path, owner, profiles, aros_control::StoreConfig::default())
    }

    /// The deployment derives this namespace from the authenticated account.
    /// HTTP request payloads never select a database or tenant schema.
    pub fn with_controls_storage(
        mut self,
        path: impl AsRef<Path>,
        owner: Scope,
        profiles: Vec<LoopProfile>,
        storage: aros_control::StoreConfig,
    ) -> aros_control::Result<Self> {
        let schedules =
            ScheduleStore::open_with_storage(path.as_ref(), owner.clone(), storage.clone())?;
        let loops = AgentLoopStore::open_with_storage(
            path.as_ref(),
            owner,
            self.executor.clone(),
            profiles,
            storage,
        )?;
        self.controls = Some(Arc::new(Controls {
            schedules: ScheduleService::new(self.clone(), schedules),
            loops: AgentLoopService::new(self.clone(), loops),
            workers: Mutex::new(None),
        }));
        Ok(self)
    }

    pub async fn shutdown(&self) -> Result<(), String> {
        let admission_result = self.begin_shutdown();
        let jobs_result = crate::jobs::join(self).await;
        let controls_result = match &self.controls { Some(controls) => controls.join().await, None => Ok(()) };
        let commands_result = self.control_executor.drain().await.map_err(|error| error.1.message);
        let harness_result = self.harness.finish_shutdown().await.map_err(|error| error.to_string());
        admission_result.and(jobs_result).and(controls_result).and(commands_result).and(harness_result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aros_execution::LocalExecutor;
    use aros_harness::Harness;
    use std::time::Duration;

    #[tokio::test]
    async fn shutdown_joins_remaining_workers_after_one_worker_panics() {
        let root = tempfile::tempdir().unwrap();
        let executor = Arc::new(LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap());
        let host = Host::new(Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap(), executor)
            .with_controls(root.path().join("control.sqlite"), Scope {
                user_id: "owner".into(), workspace_id: "workspace".into(), project_id: None,
            }, vec![]).unwrap();
        let (release, released) = tokio::sync::oneshot::channel();
        let (settled, finished) = tokio::sync::oneshot::channel();
        *host.controls.as_ref().unwrap().workers.lock().unwrap() = Some(vec![
            tokio::spawn(async { panic!("failed control worker") }),
            tokio::spawn(async move {
                released.await.unwrap();
                settled.send(()).unwrap();
            }),
        ]);
        let mut shutdown = tokio::spawn(async move { host.shutdown().await });
        let outcome = tokio::time::timeout(Duration::from_millis(50), &mut shutdown).await;
        let returned_early = outcome.is_ok();
        release.send(()).unwrap();
        finished.await.unwrap();
        let result = match outcome {
            Ok(result) => result,
            Err(_) => shutdown.await,
        }.unwrap();
        assert!(result.unwrap_err().contains("failed control worker"));
        assert!(!returned_early, "Host shutdown returned before its remaining control worker settled");
    }

    #[tokio::test]
    async fn shutdown_state_failure_still_settles_workers_and_received_model_work() {
        use aros_protocol::*;
        use aros_storage::{Connection, Sql};
        use axum::{routing::post, Json, Router};
        use serde_json::json;

        let root = tempfile::tempdir().unwrap();
        let executor = Arc::new(LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap());
        let database = root.path().join("harness.sqlite");
        let harness = Harness::open(&database, executor.clone()).unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let released = Arc::new(tokio::sync::Notify::new());
        let start = started.clone();
        let release = released.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let router = Router::new().route("/v1/chat/completions", post(move || {
            let start = start.clone();
            let release = release.clone();
            async move {
                start.notify_one();
                release.notified().await;
                Json(json!({"choices":[{"message":{"role":"assistant","content":"Retained research result"},
                    "finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":3,"total_tokens":8}}))
            }
        }));
        let provider = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        for id in ["blocked", "active"] {
            harness.submit_run(RunSpec {
                run_id: id.into(),
                scope: Scope { user_id: "owner".into(), workspace_id: "workspace".into(), ..Default::default() },
                workspace_root: executor.workspace().root().to_string_lossy().into(),
                model: ModelConfig { base_url: url.clone(), model: "fixture".into(),
                    provider_options: [("streaming".into(), json!(false))].into(), ..Default::default() },
                messages: vec![Message::text("goal", MessageRole::User, "Retain the response")],
                ..Default::default()
            }).unwrap();
        }
        let driving = harness.clone();
        let driver = tokio::spawn(async move { driving.drive("active").await });
        tokio::time::timeout(Duration::from_secs(2), started.notified()).await.unwrap();
        let writer = Connection::open_sqlite(database).unwrap();
        writer.execute_batch(Sql::new("reject one shutdown state",
            "CREATE TRIGGER block_shutdown BEFORE UPDATE ON runs
             WHEN NEW.run_id='blocked' AND json_extract(NEW.snapshot,'$.waiting_reason')='host_shutdown'
             BEGIN SELECT RAISE(ABORT, 'shutdown state unavailable'); END;", "")).unwrap();
        let host = Host::new(harness.clone(), executor).with_controls(root.path().join("control.sqlite"),
            Scope { user_id: "owner".into(), workspace_id: "workspace".into(), ..Default::default() }, vec![]).unwrap();
        let (release_worker, worker_released) = tokio::sync::oneshot::channel();
        let (settled, worker_finished) = tokio::sync::oneshot::channel();
        *host.controls.as_ref().unwrap().workers.lock().unwrap() = Some(vec![tokio::spawn(async move {
            worker_released.await.unwrap();
            settled.send(()).unwrap();
        })]);
        let mut shutdown = tokio::spawn(async move { host.shutdown().await });
        let mut early = tokio::time::timeout(Duration::from_millis(50), &mut shutdown).await.ok();
        release_worker.send(()).unwrap();
        worker_finished.await.unwrap();
        if early.is_none() {
            early = tokio::time::timeout(Duration::from_millis(50), &mut shutdown).await.ok();
        }
        let returned_early = early.is_some();
        released.notify_one();
        let retained = tokio::time::timeout(Duration::from_secs(3), driver).await.unwrap().unwrap().unwrap();
        let result = match early {
            Some(result) => result,
            None => tokio::time::timeout(Duration::from_secs(3), shutdown).await.unwrap(),
        }.unwrap();
        provider.abort();
        assert!(result.unwrap_err().contains("shutdown state unavailable"));
        assert!(!returned_early, "shutdown returned before accepted workers and model work settled");
        assert_eq!(retained.status, RunStatus::Waiting);
        assert_eq!(retained.waiting_reason.as_deref(), Some("host_shutdown"));
        assert_eq!(retained.messages.iter().filter(|message| message.role == MessageRole::Assistant).count(), 1);
        assert_eq!(harness.run_usage_summary("active").unwrap().total_tokens, Some(8));
    }
}
