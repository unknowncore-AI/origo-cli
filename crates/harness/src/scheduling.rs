mod lane;
use crate::{HarnessError, Result};
use aros_protocol::{DomainKind, DomainRef, Scope};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::Semaphore;

/// Admission bounds for model requests. Tools and human waits hold no model
/// permits; every Turn rejoins its responsibility's queue instead of retaining a Run slot.
#[derive(Clone, Debug)]
pub struct HarnessOptions {
    pub concurrent_models: usize,
    pub concurrent_models_per_user: usize,
    pub concurrent_ttcs_models_per_session: usize,
}

impl Default for HarnessOptions {
    fn default() -> Self {
        Self {
            concurrent_models: 16,
            // The shared pool bounds unconfigured accounts.
            concurrent_models_per_user: usize::MAX,
            concurrent_ttcs_models_per_session: 3,
        }
    }
}

pub(crate) fn is_ttcs(domain: &DomainRef) -> bool {
    domain.kind == DomainKind::ResearchTask && domain.id.starts_with("ttcs:")
}

pub(crate) struct Scheduler {
    slots: Arc<ModelSlots>,
    users: Mutex<HashMap<String, UserLane>>,
}

struct ModelSlots {
    options: HarnessOptions,
    total: Arc<Semaphore>,
    shared: OnceLock<Arc<Semaphore>>,
}

impl ModelSlots {
    fn new(options: HarnessOptions) -> Self {
        Self {
            total: Arc::new(Semaphore::new(options.concurrent_models)),
            shared: OnceLock::new(),
            options,
        }
    }
}

struct UserLane {
    lane: Arc<lane::Lane>,
    // Ephemeral observations of existing tool waits, never another work queue.
    dependencies: HashMap<(String, String), HashSet<String>>,
}

impl UserLane {
    fn new(slots: &Arc<ModelSlots>) -> Self {
        Self { lane: Arc::new(lane::Lane::new(slots.clone())), dependencies: HashMap::new() }
    }

    fn refresh(&self) -> Result<()> {
        self.lane.set_required_runs(self.dependencies.values().flatten().cloned().collect())
    }
}

impl Scheduler {
    pub fn new(options: HarnessOptions) -> Result<Self> {
        if options.concurrent_models == 0 || options.concurrent_models_per_user == 0
            || options.concurrent_ttcs_models_per_session == 0
        {
            return Err(HarnessError::Configuration(
                "model concurrency must be positive".into(),
            ));
        }
        Ok(Self::with_options(options))
    }

    pub(crate) fn with_options(options: HarnessOptions) -> Self {
        Self {
            slots: Arc::new(ModelSlots::new(options)),
            users: Mutex::new(HashMap::new()),
        }
    }

    pub fn bind_global(&self, semaphore: Arc<Semaphore>) -> Result<()> {
        self.slots.shared.set(semaphore).map_err(|_| {
            HarnessError::Configuration("Shared model admission is already bound".into())
        })
    }

    pub fn set_user_limit(&self, user: &str, limit: usize) -> Result<()> {
        self.users
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?
            .entry(user.into())
            .or_insert_with(|| UserLane::new(&self.slots))
            .lane.resize(limit)
    }

    pub fn model_dependencies(&self, user: &str, run: &str, call: &str, targets: HashSet<String>) -> Result<()> {
        let mut users = self.users.lock().map_err(|_| HarnessError::LockPoisoned)?;
        let owner = users.entry(user.into()).or_insert_with(|| UserLane::new(&self.slots));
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

    fn lane(&self, user: &str) -> Result<Arc<lane::Lane>> {
        Ok(self.users.lock().map_err(|_| HarnessError::LockPoisoned)?
            .entry(user.into())
            .or_insert_with(|| UserLane::new(&self.slots))
            .lane.clone())
    }

    pub async fn acquire(&self, key: &str, kind: DomainKind) -> Result<lane::Permit> {
        self.lane(key)?.acquire("", kind, None).await
    }

    pub async fn acquire_for_scope(&self, scope: &Scope, kind: DomainKind, session: Option<&str>) -> Result<lane::Permit> {
        self.lane(&scope.user_id)?.acquire(&scope.workspace_id, kind, session).await
    }

    pub async fn acquire_for_run(&self, scope: &Scope, domain: &DomainRef, run_id: &str) -> Result<lane::Permit> {
        let class = if is_ttcs(domain) {
            lane::Class::Ttcs
        } else {
            lane::Class::Domain(domain.kind)
        };
        self.lane(&scope.user_id)?
            .acquire_for_run(&scope.workspace_id, class, domain.session_id.as_deref(), Some(run_id))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{future::Future, task::{Context, Poll, Waker}};

    fn ttcs() -> DomainRef {
        DomainRef {
            kind: DomainKind::ResearchTask,
            id: "ttcs:study:branch".into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn cancel_and_resize_preserve_each_sessions_ttcs_limit() {
        let scheduler = Scheduler::new(HarnessOptions {
            concurrent_ttcs_models_per_session: 1,
            ..Default::default()
        }).unwrap();
        let scope = Scope::default();
        let branch = DomainRef { session_id: Some("one".into()), ..ttcs() };
        let first = scheduler.acquire_for_run(&scope, &branch, "first").await.unwrap();
        let mut second = Box::pin(scheduler.acquire_for_run(&scope, &branch, "second"));
        let mut third = Box::pin(scheduler.acquire_for_run(&scope, &branch, "third"));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(second.as_mut().poll(&mut cx).is_pending());
        assert!(third.as_mut().poll(&mut cx).is_pending());
        let other = DomainRef { session_id: Some("two".into()), ..ttcs() };
        let mut independent = Box::pin(scheduler.acquire_for_run(&scope, &other, "other"));
        let Poll::Ready(Ok(_other)) = independent.as_mut().poll(&mut cx) else {
            panic!("another Session must not queue behind a saturated one");
        };
        let mut lab = scope.clone();
        lab.workspace_id = "lab".into();
        let mut separate = Box::pin(scheduler.acquire_for_run(&lab, &branch, "lab"));
        assert!(matches!(separate.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
        scheduler.set_user_limit(&scope.user_id, 8).unwrap();
        drop(second);
        assert!(third.as_mut().poll(&mut cx).is_pending());
        drop(first);
        assert!(matches!(third.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
    }

    #[test]
    fn two_sessions_can_each_run_three_branches_and_still_call_main() {
        let scheduler = Scheduler::new(HarnessOptions::default()).unwrap();
        let scope = Scope::default();
        let mut cx = Context::from_waker(Waker::noop());
        let mut running = Vec::new();
        for session in ["a", "b"] {
            let branch = DomainRef { session_id: Some(session.into()), ..ttcs() };
            for run in ["one", "two", "three"] {
                let mut call = Box::pin(scheduler.acquire_for_run(&scope, &branch, run));
                let Poll::Ready(Ok(permit)) = call.as_mut().poll(&mut cx) else {
                    panic!("Session {session} should admit {run}");
                };
                running.push(permit);
            }
            let mut fourth = Box::pin(scheduler.acquire_for_run(&scope, &branch, "four"));
            assert!(fourth.as_mut().poll(&mut cx).is_pending());
        }
        let main = DomainRef { kind: DomainKind::ResearchStep, ..Default::default() };
        let mut call = Box::pin(scheduler.acquire_for_run(&scope, &main, "main"));
        assert!(matches!(call.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
    }

    #[test]
    fn queued_main_overtakes_ttcs_when_shared_capacity_returns() {
        let scheduler = Scheduler::new(HarnessOptions::default()).unwrap();
        let shared = Arc::new(Semaphore::new(0));
        scheduler.bind_global(shared.clone()).unwrap();
        let scope = Scope::default();
        let branch = ttcs();
        let spirit = DomainRef { kind: DomainKind::Spirit, ..Default::default() };
        let mut waiting = Box::pin(scheduler.acquire_for_run(&scope, &branch, "branch"));
        let mut main = Box::pin(scheduler.acquire_for_run(&scope, &spirit, "main"));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert!(main.as_mut().poll(&mut cx).is_pending());
        shared.add_permits(1);
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        let Poll::Ready(Ok(active)) = main.as_mut().poll(&mut cx) else {
            panic!("Spirit should take the shared slot before the queued TTCS turn");
        };
        assert_eq!(shared.available_permits(), 0);
        drop(active);
        assert!(matches!(waiting.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
        assert_eq!(shared.available_permits(), 1);
    }
}
