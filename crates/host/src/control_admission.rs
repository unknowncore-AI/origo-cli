use crate::ApiError;
use aros_harness::HarnessError;
use std::sync::Mutex;
use tokio::sync::{mpsc, oneshot};

type Command = Box<dyn FnOnce() + Send>;

#[derive(Default)]
pub(crate) struct Executor {
    sender: Mutex<Option<mpsc::Sender<Command>>>,
}

impl Executor {
    fn sender(&self) -> Result<mpsc::Sender<Command>, ApiError> {
        let mut sender = self.sender.lock().map_err(|_| HarnessError::LockPoisoned)?;
        if let Some(sender) = sender.as_ref() {
            return Ok(sender.clone());
        }
        let (queue, mut receiver) = mpsc::channel::<Command>(64);
        std::thread::Builder::new().name("host-control".into()).spawn(move || {
            while let Some(command) = receiver.blocking_recv() {
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(command)).is_err() {
                    tracing::error!("Host control operation panicked");
                }
            }
        }).map_err(HarnessError::Io)?;
        *sender = Some(queue.clone());
        Ok(queue)
    }

    pub(crate) async fn execute<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
    ) -> Result<T, ApiError> {
        let sender = self.sender()?;
        Self::submit(sender, work).await
    }

    async fn submit<T: Send + 'static>(
        sender: mpsc::Sender<Command>,
        work: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
    ) -> Result<T, ApiError> {
        let runtime = tokio::runtime::Handle::current();
        let (reply, result) = oneshot::channel();
        sender.send(Box::new(move || {
            let _entered = runtime.enter();
            let _ = reply.send(work());
        })).await.map_err(|_| unavailable())?;
        result.await.map_err(|_| unavailable())?
    }

    pub(crate) async fn drain(&self) -> Result<(), ApiError> {
        let sender = self.sender.lock().map_err(|_| HarnessError::LockPoisoned)?.clone();
        if let Some(sender) = sender {
            Self::submit(sender, || Ok(())).await?;
        }
        Ok(())
    }
}

fn unavailable() -> ApiError {
    HarnessError::Io(std::io::Error::other("Host control worker stopped before returning a result")).into()
}
