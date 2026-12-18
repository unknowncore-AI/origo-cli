use crate::{HarnessError, Result};
use aros_protocol::Scope;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
struct Cursor {
    scope: Scope,
    session: String,
    #[serde(rename = "loop_id", alias = "cycle")]
    agent_loop: Option<String>,
    domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin_run_id: Option<String>,
    outstanding: bool,
    position: String,
}

pub(super) struct Selection<'a> {
    pub scope: &'a Scope,
    pub session: &'a str,
    pub agent_loop: Option<&'a str>,
    pub domain: Option<&'a str>,
    pub origin_run: Option<&'a str>,
    pub outstanding: bool,
}

impl Selection<'_> {
    pub fn decode(&self, after: Option<&str>) -> Result<Option<String>> {
        let Some(encoded) = after else { return Ok(None); };
        if self.domain.is_none() && self.origin_run.is_none() {
            return Ok(after.map(str::to_owned));
        }
        let cursor = URL_SAFE_NO_PAD
            .decode(encoded)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Cursor>(&bytes).ok())
            .ok_or_else(|| HarnessError::InvalidRequest("invalid job cursor".into()))?;
        if cursor.scope != *self.scope
            || cursor.session != self.session
            || cursor.agent_loop.as_deref() != self.agent_loop
            || cursor.domain.as_deref() != self.domain
            || cursor.origin_run_id.as_deref() != self.origin_run
            || cursor.outstanding != self.outstanding
        {
            return Err(HarnessError::InvalidRequest(
                "job cursor belongs to another selection".into(),
            ));
        }
        Ok(Some(cursor.position))
    }

    pub fn encode(&self, position: String) -> Result<String> {
        if self.domain.is_none() && self.origin_run.is_none() {
            return Ok(position);
        }
        Ok(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&Cursor {
            scope: self.scope.clone(),
            session: self.session.into(),
            agent_loop: self.agent_loop.map(str::to_owned),
            domain: self.domain.map(str::to_owned),
            origin_run_id: self.origin_run.map(str::to_owned),
            outstanding: self.outstanding,
            position,
        })?))
    }
}
