//! Shared wire types generated from `contracts/schema.json`.
//!
//! Keep semantic transitions in their owning domain. This crate only carries
//! identities and wire data; a completed Run never commits a research Step.

mod generated;
pub use generated::*;

pub const SCHEMA_VERSION: u32 = 1;
pub const SCHEMA_JSON: &str = include_str!("../../../contracts/schema.json");

impl std::str::FromStr for ExternalAccess {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "none" => Ok(Self::None), "read" => Ok(Self::Read), "read_write" => Ok(Self::ReadWrite),
            _ => Err("External access must be none, read or read_write".into()),
        }
    }
}

impl RunStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled | Self::Failed)
    }
}

impl ExecutionStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Cancelled | Self::Failed | Self::TimedOut
        )
    }
}

impl Message {
    pub fn text(message_id: impl Into<String>, role: MessageRole, text: impl Into<String>) -> Self {
        Self {
            message_id: message_id.into(),
            role,
            content: vec![ContentBlock::Text { text: text.into() }],
            ..Self::default()
        }
    }
}
