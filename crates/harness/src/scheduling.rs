mod lane;
use crate::{HarnessError, Result};
use aros_protocol::{DomainKind, Scope};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Admission bounds for model requests. Tools and human waits hold no model
/// permits; every Turn rejoins its responsibility's queue instead of retaining a Run slot.
#[derive(Clone, Debug)]
pub struct HarnessOptions {
    pub concurrent_models: usize,
    pub concurrent_models_per_user: usize,
}

impl Default for HarnessOptions {
    fn default() -> Self {
        Self {
            concurrent_models: 16,
            concurrent_models_per_user: 4,
        }
    }
}

pub(crate) struct Scheduler {
    total: Arc<Semaphore>,
    shared: OnceLock<Arc<Semaphore>>,
    users: Mutex<HashMap<String, UserLane>>,
    per_user: usize,
}

struct UserLane {
    lane: Arc<lane::Lane>,
    // Ephemeral observations of existing tool waits, never another work queue.
    dependencies: HashMap<(String, String), HashSet<String>>,
}

impl UserLane {
    fn new(limit: usize) -> Self {
        Self { lane: Arc::new(lane::Lane::new(limit)), dependencies: HashMap::new() }
    }

    fn refresh(&self) -> Result<()> {
        self.lane.set_required_runs(self.dependencies.values().flatten().cloned().collect())
    }
}

impl Scheduler {
    pub fn new(options: HarnessOptions) -> Result<Self> {
        if options.concurrent_models == 0 || options.concurrent_models_per_user == 0 {
            return Err(HarnessError::Configuration(
                "model concurrency must be positive".into(),
            ));
        }
        Ok(Self::with_limits(options.concurrent_models, options.concurrent_models_per_user))
    }

    pub(crate) fn with_limits(total: usize, per_lane: usize) -> Self {
        Self {
            total: Arc::new(Semaphore::new(total)),
            shared: OnceLock::new(),
            users: Mutex::new(HashMap::new()),
            per_user: per_lane,
        }
    }

    pub fn bind_global(&self, semaphore: Arc<Semaphore>) -> Result<()> {
        self.shared.set(semaphore).map_err(|_| {
            HarnessError::Configuration("Shared model admission is already bound".into())
        })
    }

    pub fn set_user_limit(&self, user: &str, limit: usize) -> Result<()> {
        self.users
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?
            .entry(user.into())
            .or_insert_with(|| UserLane::new(self.per_user))
            .lane.resize(limit)
    }

    pub fn model_dependencies(&self, user: &str, run: &str, call: &str, targets: HashSet<String>) -> Result<()> {
        let mut users = self.users.lock().map_err(|_| HarnessError::LockPoisoned)?;
        let owner = users.entry(user.into()).or_insert_with(|| UserLane::new(self.per_user));
        let key = (run.into(), call.into());
        if targets.is_empty() {
            if owner.dependencies.remove(&key).is_none() { return Ok(()); }
        } else {
            if owner.dependencies.get(&key) == Some(&targets) { return Ok(()); }
            owner.dependencies.insert(key, targets);
        }
        owner.refresh()
    }

    pub fn clear_dependencies(&self, user: &str, run: &str, call: Option<&str>) -> Result<()> {
        let mut users = self.users.lock().map_err(|_| HarnessError::LockPoisoned)?;
        let Some(owner) = users.get_mut(user) else { return Ok(()); };
        let before = owner.dependencies.len();
        owner.dependencies.retain(|(parent, tool), _| parent != run || call.is_some_and(|id| id != tool));
        if owner.dependencies.len() != before { owner.refresh()?; }
        Ok(())
    }

    pub fn dependency_parents(&self, user: &str, run: &str) -> Result<Vec<(String, String)>> {
        let users = self.users.lock().map_err(|_| HarnessError::LockPoisoned)?;
        Ok(users.get(user).map(|owner| owner.dependencies.iter()
            .filter(|(_, targets)| targets.contains(run)).map(|(parent, _)| parent.clone()).collect())
            .unwrap_or_default())
    }

    // Background backend observers have no research Scope; retain their
    // existing single-owner admission without inventing a workspace identity.
    pub async fn acquire(&self, key: &str, kind: DomainKind) -> Result<(lane::Permit, OwnedSemaphorePermit)> {
        self.acquire_owned(key, kind, "", None, None).await
    }

    pub async fn acquire_for_scope(&self, scope: &Scope, kind: DomainKind, session: Option<&str>) -> Result<(lane::Permit, OwnedSemaphorePermit)> {
        self.acquire_owned(&scope.user_id, kind, &scope.workspace_id, session, None).await
    }

    pub async fn acquire_for_run(&self, scope: &Scope, kind: DomainKind, session: Option<&str>, run_id: &str) -> Result<(lane::Permit, OwnedSemaphorePermit)> {
        self.acquire_owned(&scope.user_id, kind, &scope.workspace_id, session, Some(run_id)).await
    }

    async fn acquire_owned(&self, key: &str, kind: DomainKind, workspace: &str, session: Option<&str>, run_id: Option<&str>) -> Result<(lane::Permit, OwnedSemaphorePermit)> {
        let lane = self
            .users
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?
            .entry(key.into())
            .or_insert_with(|| UserLane::new(self.per_user))
            .lane.clone();
        // Do not occupy a shared permit while queued behind this user's work.
        let user_permit = match run_id {
            Some(id) => lane.acquire_for_run(workspace, kind, session, Some(id)).await?,
            None => lane.acquire(workspace, kind, session).await?,
        };
        let total_permit = self
            .shared
            .get()
            .unwrap_or(&self.total)
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| HarnessError::Configuration("model scheduler closed".into()))?;
        Ok((user_permit, total_permit))
    }
}
