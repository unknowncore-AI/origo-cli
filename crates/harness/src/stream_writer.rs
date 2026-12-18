//! Bounded attempt-local transport queue. The Store still owns every durable
//! event; no transient event is published to SSE before its transaction commits.
use std::{mem::size_of, sync::Arc, time::Duration};

use serde_json::Value;
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};

use crate::{model::DeltaObserver, Harness, HarnessError, Result};

const MAX_BATCH_EVENTS: usize = 128;
const MAX_PENDING_BYTES: u32 = 1024 * 1024;
const MAX_BATCH_DELAY: Duration = Duration::from_millis(8);

struct Pending {
    data: Value,
    charge: u32,
    _permit: OwnedSemaphorePermit,
}

pub(crate) struct Completion(tokio::task::JoinHandle<Result<()>>);

impl Completion {
    /// Call after dropping the HTTP future/observer, before finalizing either a
    /// successful or failed/cancelled attempt. This also surfaces write errors.
    pub async fn finish(self) -> Result<()> {
        self.0.await.map_err(|error| {
            HarnessError::Io(std::io::Error::other(format!(
                "model stream writer failed: {error}"
            )))
        })?
    }
}

pub(crate) fn start(
    harness: Harness,
    run_id: String,
    turn_id: String,
    attempt_id: String,
) -> (DeltaObserver, Completion) {
    let (sender, mut receiver) = mpsc::channel::<Pending>(MAX_BATCH_EVENTS);
    let budget = Arc::new(Semaphore::new(MAX_PENDING_BYTES as usize));
    let observer = DeltaObserver::new(move |mut data| {
        if let Some(fields) = data.as_object_mut() {
            fields.insert("turn_id".into(), Value::String(turn_id.clone()));
            fields.insert("attempt_id".into(), Value::String(attempt_id.clone()));
        }
        let sender = sender.clone();
        let budget = budget.clone();
        async move {
            // A single valid native frame can exceed the queue budget. It takes
            // the entire budget and proceeds alone; no provider data is cut.
            let charge = retained_bytes(&data).clamp(1, MAX_PENDING_BYTES as usize) as u32;
            let permit = budget
                .acquire_many_owned(charge)
                .await
                .map_err(|_| closed())?;
            sender
                .send(Pending {
                    data,
                    charge,
                    _permit: permit,
                })
                .await
                .map_err(|_| closed())
        }
    });
    let worker = tokio::spawn(async move {
        while let Some(first) = receiver.recv().await {
            let deadline = tokio::time::Instant::now() + MAX_BATCH_DELAY;
            let mut charge = first.charge;
            let mut batch = vec![first];
            while batch.len() < MAX_BATCH_EVENTS && charge < MAX_PENDING_BYTES {
                match tokio::time::timeout_at(deadline, receiver.recv()).await {
                    Ok(Some(next)) => {
                        charge += next.charge;
                        batch.push(next);
                    }
                    Ok(None) | Err(_) => break,
                }
            }
            let mut data = Vec::with_capacity(batch.len());
            let mut permits = Vec::with_capacity(batch.len());
            for pending in batch {
                data.push(pending.data);
                permits.push(pending._permit);
            }
            harness.persist_received(&run_id, data, |harness, id, data| {
                harness.inner.store.append_model_deltas(id, data)
            }).await?;
            drop(permits);
        }
        Ok(())
    });
    (observer, Completion(worker))
}

fn closed() -> HarnessError {
    HarnessError::Io(std::io::Error::other(
        "model stream persistence consumer stopped",
    ))
}

// Account for retained strings/collections, not only payload text. BTreeMap
// entry allowance covers its node storage; this is an admission estimate, not
// a promise about the allocator or the provider assembler's separate memory.
fn retained_bytes(value: &Value) -> usize {
    let extra = match value {
        Value::String(text) => text.capacity(),
        Value::Array(items) => {
            items.capacity() * size_of::<Value>()
                + items
                    .iter()
                    .map(|item| retained_bytes(item) - size_of::<Value>())
                    .sum::<usize>()
        }
        Value::Object(fields) => fields
            .iter()
            .map(|(key, value)| 64 + key.capacity() + retained_bytes(value))
            .sum(),
        _ => 0,
    };
    size_of::<Value>() + extra
}

#[cfg(test)]
mod tests {
    use super::*;
    use aros_execution::LocalExecutor;
    use aros_protocol::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn blocked_store_backpressures_transport_then_drains_all_accepted_events() {
        let temp = tempfile::tempdir().unwrap();
        let executor = Arc::new(
            LocalExecutor::open(temp.path().join("workspace"), temp.path().join("execution"))
                .unwrap(),
        );
        let database = temp.path().join("harness.sqlite");
        let harness = Harness::open(&database, executor.clone()).unwrap();
        let before = harness
            .submit_run(RunSpec {
                run_id: "backpressure".into(),
                scope: Scope {
                    user_id: "fixture".into(),
                    workspace_id: "fixture".into(),
                    ..Default::default()
                },
                model: ModelConfig {
                    base_url: "http://127.0.0.1:9".into(),
                    model: "never-called".into(),
                    ..Default::default()
                },
                messages: vec![Message::text("goal", MessageRole::User, "Fixture")],
                workspace_root: executor.workspace().root().to_string_lossy().into(),
                ..Default::default()
            })
            .unwrap();
        let (observer, completion) = start(
            harness.clone(),
            "backpressure".into(),
            "turn".into(),
            "attempt".into(),
        );
        // Model storage is busy, while the async runtime must remain available.
        let locked = harness.inner.store.connection.lock().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let progress = accepted.clone();
        let producer = tokio::spawn(async move {
            for index in 0..1_024 {
                observer
                    .publish(json!({"data":{"index":index},"text_delta":"研究"}))
                    .await
                    .unwrap();
                progress.fetch_add(1, Ordering::SeqCst);
            }
        });
        tokio::time::sleep(Duration::from_millis(25)).await;
        let pending = accepted.load(Ordering::SeqCst);
        assert!(pending > 0 && pending <= 2 * MAX_BATCH_EVENTS);
        assert!(!producer.is_finished());
        drop(locked);
        tokio::time::timeout(Duration::from_secs(5), producer)
            .await
            .unwrap()
            .unwrap();
        completion.finish().await.unwrap();
        let events = harness
            .read_events("backpressure", before.last_event_seq, 2_000)
            .unwrap();
        assert_eq!(events.len(), 1_024);
        for (index, event) in events.iter().enumerate() {
            assert_eq!(event.data["data"]["index"], index);
            assert_eq!(event.data["text_delta"], "研究");
            assert_eq!(event.data["turn_id"], "turn");
            assert_eq!(event.data["attempt_id"], "attempt");
            assert_eq!(event.seq, before.last_event_seq + 1 + index as u64);
        }
        assert_eq!(
            harness.get_run("backpressure").unwrap().revision,
            before.revision
        );
        drop(harness);
        let reopened = Harness::open(&database, executor).unwrap();
        assert_eq!(
            reopened
                .read_events("backpressure", before.last_event_seq, 2_000)
                .unwrap(),
            events
        );
    }
}
