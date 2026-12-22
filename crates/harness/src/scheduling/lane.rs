use super::ModelSlots;
use crate::{HarnessError, Result};
use aros_protocol::DomainKind;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
};
use tokio::sync::{Notify, OwnedSemaphorePermit};

pub(super) struct Lane {
    slots: Arc<ModelSlots>,
    state: Mutex<State>,
}
struct State {
    limit: usize,
    active: usize,
    ttcs_limit: usize,
    ttcs_active: HashMap<Owner, usize>,
    next: u64,
    waiting: VecDeque<Group>,
    required_runs: HashSet<String>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Class {
    Domain(DomainKind),
    Ttcs,
}
impl Class {
    fn is_main(self) -> bool {
        matches!(
            self,
            Self::Domain(DomainKind::ResearchStep | DomainKind::Spirit | DomainKind::Standalone)
        )
    }
}
struct Group {
    class: Class,
    owners: VecDeque<OwnerQueue>,
    required_next: bool,
}
#[derive(Clone, Eq, Hash, PartialEq)]
struct Owner {
    workspace: String,
    session: Option<String>,
}
struct OwnerQueue {
    key: Owner,
    waiters: VecDeque<Waiter>,
    // Ordinary/required rotation: enqueue order until the first admission.
    last_served: [u64; 2],
}
#[derive(Clone, Copy)]
struct Selection {
    owner: usize,
    waiter: usize,
    required: bool,
}
impl Group {
    fn next(&self, state: &State) -> Option<Selection> {
        let required_runs = &state.required_runs;
        let mut candidates: [Option<(u64, usize, usize)>; 2] = [None, None];
        for (owner_index, owner) in self.owners.iter().enumerate() {
            if self.class == Class::Ttcs
                && state.ttcs_active.get(&owner.key).copied().unwrap_or(0) >= state.ttcs_limit
            {
                continue;
            }
            let mut first = [None, None];
            if required_runs.is_empty() {
                first[0] = (!owner.waiters.is_empty()).then_some(0);
            } else {
                for (waiter_index, waiter) in owner.waiters.iter().enumerate() {
                    let class = usize::from(
                        waiter
                            .run_id
                            .as_ref()
                            .is_some_and(|id| required_runs.contains(id)),
                    );
                    first[class].get_or_insert(waiter_index);
                    if first.iter().all(Option::is_some) {
                        break;
                    }
                }
            }
            for class in 0..2 {
                if let Some(waiter_index) = first[class] {
                    let served = owner.last_served[class];
                    if candidates[class].is_none_or(|current| served < current.0) {
                        candidates[class] = Some((served, owner_index, waiter_index));
                    }
                }
            }
        }
        let preferred = usize::from(self.required_next);
        let class = if candidates[preferred].is_some() {
            preferred
        } else {
            1 - preferred
        };
        candidates[class].map(|(_, owner, waiter)| Selection {
            owner,
            waiter,
            required: class == 1,
        })
    }
}
struct Waiter {
    ticket: u64,
    ready: Arc<Notify>,
    run_id: Option<String>,
}
impl State {
    fn selected(&self) -> Option<(usize, Selection)> {
        if self.active >= self.limit {
            return None;
        }
        // A saturated Session must not block another Session or other kinds of work.
        self.waiting.iter().enumerate().find_map(|(index, group)| {
            if group.class == Class::Ttcs && self.waiting.iter().any(|g| g.class.is_main()) {
                return None;
            }
            group.next(self).map(|next| (index, next))
        })
    }

    fn admit(&mut self, index: usize, next: Selection) -> Option<Owner> {
        let mut group = self.waiting.remove(index).unwrap();
        let mut owner = group.owners.remove(next.owner).unwrap();
        owner.waiters.remove(next.waiter);
        owner.last_served[usize::from(next.required)] = self.next;
        self.next += 1;
        self.active += 1;
        let ttcs_owner = (group.class == Class::Ttcs).then(|| {
            *self.ttcs_active.entry(owner.key.clone()).or_default() += 1;
            owner.key.clone()
        });
        group.required_next = !next.required;
        if !owner.waiters.is_empty() {
            group.owners.push_back(owner);
        }
        if !group.owners.is_empty() {
            self.waiting.push_back(group);
        }
        self.notify_next();
        ttcs_owner
    }

    fn notify_next(&self) {
        if let Some((index, next)) = self.selected() {
            self.waiting[index].owners[next.owner].waiters[next.waiter]
                .ready
                .notify_one();
        }
    }
}
pub(crate) struct Permit {
    lane: Arc<Lane>,
    ticket: u64,
    ttcs_owner: Option<Owner>,
    slot: Option<OwnedSemaphorePermit>,
}
impl Lane {
    pub fn new(slots: Arc<ModelSlots>) -> Self {
        Self {
            state: Mutex::new(State {
                limit: slots.options.concurrent_models_per_user,
                active: 0,
                ttcs_limit: slots.options.concurrent_ttcs_models_per_session,
                ttcs_active: HashMap::new(),
                next: 0,
                waiting: VecDeque::new(),
                required_runs: HashSet::new(),
            }),
            slots,
        }
    }
    pub fn resize(&self, limit: usize) -> Result<()> {
        if limit == 0 {
            return Err(HarnessError::Configuration(
                "model concurrency must be positive".into(),
            ));
        }
        let mut state = self.state.lock().map_err(|_| HarnessError::LockPoisoned)?;
        state.limit = limit;
        state.notify_next();
        Ok(())
    }
    pub fn set_required_runs(&self, required: HashSet<String>) -> Result<()> {
        let mut state = self.state.lock().map_err(|_| HarnessError::LockPoisoned)?;
        if state.required_runs != required {
            state.required_runs = required;
            state.notify_next();
        }
        Ok(())
    }
    pub async fn acquire(
        self: &Arc<Self>,
        workspace: &str,
        kind: DomainKind,
        session: Option<&str>,
    ) -> Result<Permit> {
        self.acquire_for_run(workspace, Class::Domain(kind), session, None)
            .await
    }
    pub async fn acquire_for_run(
        self: &Arc<Self>,
        workspace: &str,
        class: Class,
        session: Option<&str>,
        run_id: Option<&str>,
    ) -> Result<Permit> {
        let ready = Arc::new(Notify::new());
        let ticket =
            {
                let mut state = self.state.lock().map_err(|_| HarnessError::LockPoisoned)?;
                let ticket = state.next;
                state.next += 1;
                let waiter = Waiter {
                    ticket,
                    ready: ready.clone(),
                    run_id: run_id.map(str::to_owned),
                };
                let position = state
                    .waiting
                    .iter()
                    .position(|group| group.class == class)
                    .unwrap_or_else(|| {
                        state.waiting.push_back(Group {
                            class,
                            owners: VecDeque::new(),
                            required_next: true,
                        });
                        state.waiting.len() - 1
                    });
                let group = &mut state.waiting[position];
                if let Some(owner) = group.owners.iter_mut().find(|owner| {
                    owner.key.workspace == workspace && owner.key.session.as_deref() == session
                }) {
                    owner.waiters.push_back(waiter);
                } else {
                    group.owners.push_back(OwnerQueue {
                        key: Owner {
                            workspace: workspace.into(),
                            session: session.map(str::to_owned),
                        },
                        waiters: VecDeque::from([waiter]),
                        last_served: [ticket; 2],
                    });
                }
                if class.is_main() && state.waiting[0].class == Class::Ttcs {
                    state.notify_next();
                }
                ticket
            };
        let mut permit = Permit {
            lane: self.clone(),
            ticket,
            ttcs_owner: None,
            slot: None,
        };
        let total = self.slots.shared.get().unwrap_or(&self.slots.total);
        let mut slot = None;
        loop {
            let notified = ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let selected = {
                let mut state = self.state.lock().map_err(|_| HarnessError::LockPoisoned)?;
                let selected = state.selected().filter(|(index, next)| {
                    state.waiting[*index].owners[next.owner].waiters[next.waiter].ticket == ticket
                });
                if let Some((index, next)) = selected {
                    if let Some(granted) = slot
                        .take()
                        .or_else(|| total.clone().try_acquire_owned().ok())
                    {
                        permit.ttcs_owner = state.admit(index, next);
                        permit.slot = Some(granted);
                        return Ok(permit);
                    }
                }
                selected.is_some()
            };
            if selected {
                slot =
                    Some(total.clone().acquire_owned().await.map_err(|_| {
                        HarnessError::Configuration("model scheduler closed".into())
                    })?);
            } else {
                drop(slot.take());
                notified.await;
            }
        }
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        if let Ok(mut state) = self.lane.state.lock() {
            if self.slot.is_some() {
                state.active -= 1;
                if let Some(owner) = self.ttcs_owner.take() {
                    let count = state.ttcs_active.get_mut(&owner).unwrap();
                    *count -= 1;
                    if *count == 0 {
                        state.ttcs_active.remove(&owner);
                    }
                }
            } else {
                for group in &mut state.waiting {
                    for owner in &mut group.owners {
                        owner.waiters.retain(|waiter| waiter.ticket != self.ticket);
                    }
                    group.owners.retain(|owner| !owner.waiters.is_empty());
                }
                state.waiting.retain(|group| !group.owners.is_empty());
            }
            state.notify_next();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::Future,
        sync::atomic::{AtomicUsize, Ordering},
        task::{Context, Poll, Wake, Waker},
    };

    #[derive(Default)]
    struct Wakes(AtomicUsize);

    fn test_lane(limit: usize) -> Arc<Lane> {
        Arc::new(Lane::new(Arc::new(ModelSlots::new(
            crate::HarnessOptions {
                concurrent_models_per_user: limit,
                ..Default::default()
            },
        ))))
    }
    impl Wake for Wakes {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn live_dependencies_share_slots_with_bulk_work_and_withdraw_before_admission() {
        fn admitted(
            future: &mut std::pin::Pin<Box<impl Future<Output = Result<Permit>>>>,
            waker: &Waker,
        ) -> Permit {
            match future.as_mut().poll(&mut Context::from_waker(waker)) {
                Poll::Ready(Ok(permit)) => permit,
                _ => panic!("the next fair request must receive the slot"),
            }
        }
        let lane = test_lane(1);
        let waker = Waker::from(Arc::new(Wakes::default()));
        let active = admitted(
            &mut Box::pin(lane.acquire("workspace", DomainKind::ResearchTask, None)),
            &waker,
        );
        let queued = |kind, session: Option<&'static str>, run_id: &'static str| {
            let wakes = Arc::new(Wakes::default());
            let waker = Waker::from(wakes.clone());
            let mut future = Box::pin(lane.acquire_for_run(
                "workspace",
                Class::Domain(kind),
                session,
                Some(run_id),
            ));
            assert!(future
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending());
            (future, wakes, waker)
        };
        let mut bulk: VecDeque<_> = (0..32)
            .map(|_| queued(DomainKind::ResearchTask, None, "bulk"))
            .collect();
        // These needed calls share the bulk owner's queue and must get past
        // its earlier ordinary prefix, preserving their own FIFO.
        let mut a0 = queued(DomainKind::ResearchTask, None, "a0");
        let mut a1 = queued(DomainKind::ResearchTask, None, "a1");
        let mut b0 = queued(DomainKind::ResearchTask, Some("b"), "b0");
        let mut b1 = queued(DomainKind::ResearchTask, Some("b"), "b1");
        let mut ordinary = queued(DomainKind::ResearchTask, Some("ordinary"), "ordinary");
        let mut observer = queued(DomainKind::Observer, None, "observer");
        lane.set_required_runs(["a0", "a1", "b0", "b1"].map(str::to_owned).into())
            .unwrap();
        assert_eq!(a0.1 .0.load(Ordering::Relaxed), 0);
        drop(active);
        assert_eq!(a0.1 .0.load(Ordering::Relaxed), 1);
        assert_eq!(bulk[0].1 .0.load(Ordering::Relaxed), 0);
        let required = admitted(&mut a0.0, &a0.2);
        // Dependencies do not displace another responsibility or an active call.
        lane.resize(2).unwrap();
        let observer = admitted(&mut observer.0, &observer.2);
        lane.resize(1).unwrap();
        drop(required);
        assert_eq!(bulk[0].1 .0.load(Ordering::Relaxed), 0);
        drop(observer);
        let (mut first, _, waker) = bulk.pop_front().unwrap();
        drop(admitted(&mut first, &waker));
        // Independent owner rotation for each class: b precedes a's next
        // required turn; the ordinary Session precedes the next bulk turn.
        drop(admitted(&mut b0.0, &b0.2));
        drop(admitted(&mut ordinary.0, &ordinary.2));
        drop(admitted(&mut a1.0, &a1.2));
        let (mut second, _, waker) = bulk.pop_front().unwrap();
        drop(admitted(&mut second, &waker));
        let required = admitted(&mut b1.0, &b1.2);
        // Withdrawing a newly notified requirement changes the next ticket.
        // A stale wake must not permit it to jump its ordinary FIFO prefix.
        let mut withdrawn = queued(DomainKind::ResearchTask, None, "withdrawn");
        lane.set_required_runs(["withdrawn".to_owned()].into())
            .unwrap();
        drop(required); // ordinary turn
        let (mut third, _, waker) = bulk.pop_front().unwrap();
        drop(admitted(&mut third, &waker));
        assert_eq!(withdrawn.1 .0.load(Ordering::Relaxed), 1);
        lane.set_required_runs(HashSet::new()).unwrap();
        assert!(withdrawn
            .0
            .as_mut()
            .poll(&mut Context::from_waker(&withdrawn.2))
            .is_pending());
        let (mut fourth, _, waker) = bulk.pop_front().unwrap();
        drop(admitted(&mut fourth, &waker));
        drop(withdrawn);
        drop(bulk);
        drop(admitted(
            &mut Box::pin(lane.acquire("workspace", DomainKind::ResearchTask, None)),
            &waker,
        ));
    }

    #[test]
    fn sessions_share_a_responsibility_with_bulk_work_without_losing_capacity_or_wakes() {
        fn admitted(
            future: &mut std::pin::Pin<Box<impl Future<Output = Result<Permit>>>>,
            waker: &Waker,
        ) -> Permit {
            match future.as_mut().poll(&mut Context::from_waker(waker)) {
                Poll::Ready(Ok(permit)) => permit,
                _ => panic!("the selected owner must receive the available slot"),
            }
        }
        let lane = test_lane(1);
        let waker = Waker::from(Arc::new(Wakes::default()));
        let active = admitted(
            &mut Box::pin(lane.acquire("workspace", DomainKind::ResearchTask, None)),
            &waker,
        );
        let queued = |workspace: &'static str, kind, session: Option<&'static str>| {
            let wakes = Arc::new(Wakes::default());
            let waker = Waker::from(wakes.clone());
            let mut future = Box::pin(lane.acquire(workspace, kind, session));
            assert!(future
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending());
            (future, wakes, waker)
        };
        let mut background: Vec<_> = (0..32)
            .map(|_| queued("workspace", DomainKind::ResearchTask, None))
            .collect();
        let session_a0 = queued("workspace", DomainKind::ResearchTask, Some("a"));
        let mut session_a1 = queued("workspace", DomainKind::ResearchTask, Some("a"));
        let mut session_b = queued("workspace", DomainKind::ResearchTask, Some("b"));
        let mut other_workspace = queued("other", DomainKind::ResearchTask, Some("a"));
        let mut observer = queued("workspace", DomainKind::Observer, None);

        drop(background.remove(5)); // a cancelled non-head item does not disturb order
        drop(active);
        assert_eq!(background[0].1 .0.load(Ordering::Relaxed), 1);
        assert!(background[1..]
            .iter()
            .all(|(_, wakes, _)| wakes.0.load(Ordering::Relaxed) == 0));
        assert_eq!(session_a0.1 .0.load(Ordering::Relaxed), 0);
        let (mut first, _, waker) = background.remove(0);
        let first = admitted(&mut first, &waker);
        lane.resize(2).unwrap();
        assert_eq!(observer.1 .0.load(Ordering::Relaxed), 1);
        assert_eq!(session_a0.1 .0.load(Ordering::Relaxed), 0);
        let observer_permit = admitted(&mut observer.0, &observer.2);
        // Outer responsibility rotation still wins; shrinking retains both
        // admitted calls and waits until capacity really becomes available.
        lane.resize(1).unwrap();
        drop(first);
        assert_eq!(session_a0.1 .0.load(Ordering::Relaxed), 0);
        drop(observer_permit);
        assert_eq!(session_a0.1 .0.load(Ordering::Relaxed), 1);
        assert_eq!(session_b.1 .0.load(Ordering::Relaxed), 0);
        drop(session_a0); // cancelling the notified head passes exactly its slot
        assert_eq!(session_a1.1 .0.load(Ordering::Relaxed), 1);
        assert_eq!(session_b.1 .0.load(Ordering::Relaxed), 0);
        let a = admitted(&mut session_a1.0, &session_a1.2);
        let mut next_turn = queued("workspace", DomainKind::ResearchTask, Some("a"));
        drop(a);
        assert_eq!(session_b.1 .0.load(Ordering::Relaxed), 1);
        assert_eq!(other_workspace.1 .0.load(Ordering::Relaxed), 0);
        let b = admitted(&mut session_b.0, &session_b.2);
        drop(b);
        assert_eq!(other_workspace.1 .0.load(Ordering::Relaxed), 1);
        let other = admitted(&mut other_workspace.0, &other_workspace.2);
        drop(other);
        assert_eq!(background[0].1 .0.load(Ordering::Relaxed), 1);
        assert_eq!(next_turn.1 .0.load(Ordering::Relaxed), 0);
        let (mut next_background, _, waker) = background.remove(0);
        drop(admitted(&mut next_background, &waker));
        assert_eq!(next_turn.1 .0.load(Ordering::Relaxed), 1);
        assert!(background
            .iter()
            .all(|(_, wakes, _)| wakes.0.load(Ordering::Relaxed) == 0));
        drop(admitted(&mut next_turn.0, &next_turn.2));
        assert_eq!(background[0].1 .0.load(Ordering::Relaxed), 1);
        drop(background);
        // No permit or queue group remains stranded by cancellation/resize.
        drop(admitted(
            &mut Box::pin(lane.acquire("workspace", DomainKind::ResearchTask, None)),
            &waker,
        ));
    }

    #[test]
    fn releasing_one_slot_wakes_only_the_next_live_ticket() {
        let lane = test_lane(1);
        let active_waker = Waker::from(Arc::new(Wakes::default()));
        let mut active = Box::pin(lane.acquire("workspace", DomainKind::ResearchTask, None));
        let Poll::Ready(Ok(active)) = active
            .as_mut()
            .poll(&mut Context::from_waker(&active_waker))
        else {
            panic!("first model slot must be available");
        };
        let mut waiting = Vec::new();
        for _ in 0..32 {
            let wakes = Arc::new(Wakes::default());
            let waker = Waker::from(wakes.clone());
            let mut future = Box::pin(lane.acquire("workspace", DomainKind::ResearchTask, None));
            assert!(future
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending());
            waiting.push((future, wakes, waker));
        }
        // Cancelling a non-head ticket must neither strand its successor nor
        // awaken unrelated Runs while this model call still occupies the lane.
        drop(waiting.remove(5));
        drop(active);
        assert_eq!(waiting[0].1 .0.load(Ordering::Relaxed), 1);
        assert!(waiting[1..]
            .iter()
            .all(|(_, wakes, _)| wakes.0.load(Ordering::Relaxed) == 0));
        let (mut head, _, waker) = waiting.remove(0);
        let Poll::Ready(Ok(admitted)) = head.as_mut().poll(&mut Context::from_waker(&waker)) else {
            panic!("FIFO head must receive the released slot");
        };
        assert!(waiting
            .iter()
            .all(|(_, wakes, _)| wakes.0.load(Ordering::Relaxed) == 0));
        drop(admitted);
        assert_eq!(waiting[0].1 .0.load(Ordering::Relaxed), 1);
        assert!(waiting[1..]
            .iter()
            .all(|(_, wakes, _)| wakes.0.load(Ordering::Relaxed) == 0));
        // If that awakened task is cancelled before polling, its next live
        // successor receives the same available slot.
        drop(waiting.remove(0));
        assert_eq!(waiting[0].1 .0.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn bulk_background_work_cannot_starve_dialogue_or_main_research() {
        let lane = test_lane(1);
        let active = lane
            .acquire("workspace", DomainKind::ResearchTask, None)
            .await
            .unwrap();
        let waker = Waker::from(Arc::new(Wakes::default()));
        let mut context = Context::from_waker(&waker);
        let mut background = VecDeque::new();
        for _ in 0..32 {
            let mut future = Box::pin(lane.acquire("workspace", DomainKind::ResearchTask, None));
            assert!(future.as_mut().poll(&mut context).is_pending());
            background.push_back(future);
        }
        let mut observer = Box::pin(lane.acquire("workspace", DomainKind::Observer, None));
        let mut spirit = Box::pin(lane.acquire("workspace", DomainKind::Spirit, None));
        let mut core = Box::pin(lane.acquire("workspace", DomainKind::ResearchStep, None));
        assert!(observer.as_mut().poll(&mut context).is_pending());
        assert!(spirit.as_mut().poll(&mut context).is_pending());
        assert!(core.as_mut().poll(&mut context).is_pending());
        drop(active);
        drop(background.pop_front().unwrap().await.unwrap());
        // A whole batch was queued earlier, but each responsibility gets its
        // turn before the next background item; a released permit is never lost.
        let Poll::Ready(Ok(observer)) = observer.as_mut().poll(&mut context) else {
            panic!("observer must follow one background request, not its batch");
        };
        assert!(background
            .front_mut()
            .unwrap()
            .as_mut()
            .poll(&mut context)
            .is_pending());
        drop(observer);
        // Cancellation of the next responsibility must pass its slot onward.
        drop(spirit);
        let Poll::Ready(Ok(core)) = core.as_mut().poll(&mut context) else {
            panic!("main research must receive the cancelled dialogue slot");
        };
        drop(core);
        let Poll::Ready(Ok(background)) =
            background.front_mut().unwrap().as_mut().poll(&mut context)
        else {
            panic!("background work must continue in FIFO order");
        };
        drop(background);
    }

    #[tokio::test]
    async fn resize_preserves_active_calls_and_cancelled_waiters_do_not_block() {
        let lane = test_lane(2);
        let first = lane
            .acquire("workspace", DomainKind::ResearchTask, None)
            .await
            .unwrap();
        let second = lane
            .acquire("workspace", DomainKind::ResearchTask, None)
            .await
            .unwrap();
        lane.resize(1).unwrap();
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(10),
            lane.acquire("workspace", DomainKind::ResearchTask, None)
        )
        .await
        .is_err());
        drop(first);
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(10),
            lane.acquire("workspace", DomainKind::ResearchTask, None)
        )
        .await
        .is_err());
        drop(second);
        let third = lane
            .acquire("workspace", DomainKind::ResearchTask, None)
            .await
            .unwrap();
        lane.resize(2).unwrap();
        let fourth = lane
            .acquire("workspace", DomainKind::ResearchTask, None)
            .await
            .unwrap();
        drop((third, fourth));
    }
}
