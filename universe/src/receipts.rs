//! Recover an accepted publication without reconstructing its old request.
use super::{Error, ObjectRef, Result, Scope, Store, Q};
use aros_storage::OptionalExtension;
use serde_json::Value;

impl Store {
    pub fn publication_receipt(&self, command_id: &str, scope: &Scope) -> Result<Option<Value>> {
        self.check_storage()?;
        scope.key()?;
        if command_id.trim().is_empty() {
            return Err(Error::Invalid("command_id must not be empty".into()));
        }
        let saved: Option<String> = self
            .connection
            .query_row(Q::Replay.sql(), [command_id], |row| row.get(1))
            .optional()?;
        let Some(saved) = saved else { return Ok(None) };
        let receipt: Value = serde_json::from_str(&saved)?;
        // Publication commands belong to the exact original owner. A project
        // inheriting readable user material does not inherit that command.
        let owner: Scope =
            serde_json::from_value(receipt["scope"].clone()).map_err(|_| Error::NotFound)?;
        if owner != *scope || serde_json::from_value::<ObjectRef>(receipt["ref"].clone()).is_err() {
            return Err(Error::NotFound);
        }
        Ok(Some(receipt))
    }
}
