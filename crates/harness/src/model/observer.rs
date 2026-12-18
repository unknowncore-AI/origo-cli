use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use serde_json::Value;

use crate::Result;

type Observed = Pin<Box<dyn Future<Output = Result<()>> + Send>>;

#[derive(Clone)]
pub(crate) struct DeltaObserver {
    callback: Arc<dyn Fn(Value) -> Observed + Send + Sync>,
    received: Arc<AtomicBool>,
}

impl DeltaObserver {
    pub fn new<F, Fut>(callback: F) -> Self
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        Self {
            callback: Arc::new(move |value| Box::pin(callback(value))),
            received: Arc::new(AtomicBool::new(false)),
        }
    }

    pub async fn publish(&self, value: Value) -> Result<()> {
        (self.callback)(value).await
    }

    pub fn finish_receiving(&self) {
        self.received.store(true, Ordering::Release);
    }

    pub fn response_received(&self) -> bool {
        self.received.load(Ordering::Acquire)
    }
}

impl<F> From<Arc<F>> for DeltaObserver
where
    F: Fn(Value) + Send + Sync + ?Sized + 'static,
{
    fn from(callback: Arc<F>) -> Self {
        Self::new(move |value| {
            callback(value);
            std::future::ready(Ok(()))
        })
    }
}
