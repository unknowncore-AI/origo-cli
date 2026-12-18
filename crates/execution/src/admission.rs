//! A short-lived owner of a registered execution before native dispatch. This
//! lets callers close their owning transaction before waiting on native launch.
use crate::{storage, Result};
use aros_protocol::{ExecutionReceipt, ExecutionStatus};
use std::path::PathBuf;

pub struct PreparedExecution {
    launch: Option<Box<dyn FnOnce() -> Result<ExecutionReceipt> + Send>>,
    abandoned: Option<(PathBuf, ExecutionReceipt)>,
    is_new: bool,
}

impl PreparedExecution {
    pub(crate) fn new(
        directory: PathBuf,
        receipt: ExecutionReceipt,
        launch: impl FnOnce() -> Result<ExecutionReceipt> + Send + 'static,
    ) -> Self {
        Self {
            launch: Some(Box::new(launch)),
            abandoned: Some((directory, receipt)),
            is_new: true,
        }
    }
    pub(crate) fn existing(receipt: ExecutionReceipt) -> Self {
        Self {
            launch: Some(Box::new(move || Ok(receipt))),
            abandoned: None,
            is_new: false,
        }
    }
    pub fn is_new(&self) -> bool {
        self.is_new
    }
    pub fn launch(mut self) -> Result<ExecutionReceipt> {
        self.abandoned = None;
        self.launch.take().expect("prepared native launch")()
    }
}

impl Drop for PreparedExecution {
    fn drop(&mut self) {
        if let Some((directory, mut receipt)) = self.abandoned.take() {
            // The launch closure still holds the original receipt lease, and
            // no native dispatch has happened. A failed owning transaction or
            // dropped HTTP request must not leave a ghost queued computation.
            receipt.status = ExecutionStatus::Cancelled;
            receipt.completed_at = Some(crate::process::now());
            receipt.error = Some("native registration was abandoned before launch".into());
            let _ = storage::write_json(&directory.join("receipt.json"), &receipt);
        }
    }
}
