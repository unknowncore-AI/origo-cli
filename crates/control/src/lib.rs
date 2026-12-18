//! Durable triggers and external-agent attachments. Harness and execution remain
//! the authorities for Runs and processes; this crate never commits a Step.
mod agent_loop;
mod loop_output;
mod loop_protocol;
mod migration;
mod schedule;
mod store;
mod changes;

pub use agent_loop::*;
pub use aros_storage::{BackendConfig, PostgresConfig, StoreConfig, TlsMode};
pub use migration::{migrate_sqlite_to_postgres, MigrationReceipt};
pub use schedule::*;
pub use store::{now_ms, ControlError, Result};

pub use aros_protocol::{
    AgentLoopSpec, FiringState, LoopAttachment, LoopCancelRequest, LoopCreateRequest, LoopInput,
    LoopInputRequest, LoopInputState, LoopProfile, LoopProtocol, ResearchOperation,
    ScheduleEnabledRequest, ScheduleFiring, SchedulePutRequest, ScheduleSnapshot, ScheduleSpec,
    ScheduleTarget, ScheduleTrigger,
};
