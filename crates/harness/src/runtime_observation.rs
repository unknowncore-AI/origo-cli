//! Operating facts travel with an existing input or tool result. Admission
//! retains the sent block so later requests preserve their original prefix.
mod legacy;
use crate::{budgets, Harness, Result};
use aros_protocol::{ContentBlock, Message, MessageRole, RunSnapshot, UsageSummary};
use serde_json::{json, Value};

pub(crate) const USAGE_EXTENSION: &str = "_aros_runtime_usage";
fn usage(value: &UsageSummary, limit: Option<u64>) -> Value {
    let mut result = json!({});
    if let Some(limit) = limit {
        result["max_total_tokens"] = json!(limit);
        if let Some(total) = value.total_tokens {
            result["remaining_tokens"] = json!(limit.saturating_sub(total));
        } else {
            result["remaining_tokens_upper_bound"] =
                json!(limit.saturating_sub(value.known_total_tokens));
        }
    }
    result
}

// Announce actual limit changes and successively tighter remaining headroom.
// Finalization supplies the closing instruction at its own boundary.
fn notice_due(previous: Option<&Value>, current: &Value) -> bool {
    for scope in ["run", "shared"] {
        for (limit, remaining, upper_bound) in [
            ("max_total_tokens", "remaining_tokens", "remaining_tokens_upper_bound"),
            ("max_turns", "turns_remaining", "turns_remaining"),
        ] {
            let before = previous.map(|facts| &facts[scope]).unwrap_or(&Value::Null);
            let after = &current[scope];
            let old_limit = before[limit].as_u64();
            let new_limit = after[limit].as_u64();
            if old_limit != new_limit { return true; }
            if new_limit.is_none() { continue; }
            let old_exact = before[remaining].as_u64();
            let new_exact = after[remaining].as_u64();
            if old_exact.is_some() != new_exact.is_some() { return true; }
            let old = old_exact.or_else(|| before[upper_bound].as_u64());
            let new = new_exact.or_else(|| after[upper_bound].as_u64());
            if let Some(new) = new {
                if old.is_none_or(|old| new > old || (new < old && new <= old / 2)) {
                    return true;
                }
            }
        }
    }
    false
}

impl Harness {
    pub(crate) fn add_usage_observation(
        &self,
        snapshot: &RunSnapshot,
        messages: &mut [Message],
    ) -> Result<()> {
        let Some(message) = messages
            .last()
            .filter(|message| matches!(message.role, MessageRole::User | MessageRole::Tool))
        else {
            return Ok(());
        };
        // A retry/reconfigured route may reuse the same trailing input. The
        // observation already sent with it is immutable historical context.
        if message.provider_extensions.contains_key(USAGE_EXTENSION) {
            return Ok(());
        }
        let previous = messages.iter().rev().find_map(|message| {
            message.provider_extensions.get(USAGE_EXTENSION).and_then(|value| value.get("facts"))
        });
        if snapshot.spec.budget.max_total_tokens.is_none()
            && snapshot.spec.budget.max_turns.is_none()
            && snapshot.spec.budget_group_id.is_none()
            && previous.is_none()
        {
            return Ok(());
        }
        let mut connection = self.inner.store.reader()?;
        let db = connection.snapshot_transaction()?;
        let mut run = if snapshot.spec.budget.max_total_tokens.is_some() {
            usage(&budgets::run_usage(&db, &snapshot.spec.run_id)?, snapshot.spec.budget.max_total_tokens)
        } else {
            json!({})
        };
        if let Some(limit) = snapshot.spec.budget.max_turns {
            run["max_turns"] = json!(limit);
            run["turns_remaining"] = json!(limit.saturating_sub(snapshot.turn_count));
        }
        let mut facts = json!({"run":run});
        if let Some(id) = &snapshot.spec.budget_group_id {
            let group = budgets::group_snapshot(&db, id)?;
            facts["shared"] = usage(&group.usage, group.max_total_tokens);
        }
        db.commit()?;
        if !notice_due(previous, &facts) { return Ok(()); }
        if let Some(previous) = previous {
            // A lifted limit must be explicit: historical notices stay intact.
            for scope in ["run", "shared"] {
                for limit in ["max_total_tokens", "max_turns"] {
                    if previous[scope][limit].as_u64().is_some() && facts[scope][limit].is_null() {
                        if facts[scope].is_null() { facts[scope] = json!({}); }
                        facts[scope][limit] = json!("unlimited");
                    }
                }
            }
        }
        let message = messages.last_mut().expect("trailing input exists");
        // Adapters with structured tool results retain the original result and
        // carry these facts beside it. This marker never reaches provider fields.
        message.provider_extensions.insert(
            USAGE_EXTENSION.into(),
            json!({"content_index": message.content.len(), "facts": facts}),
        );
        message.content.push(ContentBlock::Text {
            text: format!("\nRuntime usage observation\n{facts}"),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incomplete_usage_reports_only_a_remaining_upper_bound() {
        let mut summary = UsageSummary {
            known_total_tokens: 80,
            total_tokens: Some(80),
            ..Default::default()
        };
        assert_eq!(usage(&summary, Some(100))["remaining_tokens"], 20);
        summary.total_tokens = None;
        summary.unknown_attempt_ids.push("unreported".into());
        let observed = usage(&summary, Some(100));
        assert!(observed.get("remaining_tokens").is_none());
        assert_eq!(observed["remaining_tokens_upper_bound"], 20);
        assert!(observed.get("unknown_attempts").is_none());
        assert!(observed.get("known_total_tokens").is_none());
        assert!(usage(&summary, None)
            .get("remaining_tokens_upper_bound")
            .is_none());
    }

    #[test]
    fn allowances_update_at_meaningful_headroom_changes() {
        let facts = |turns| json!({"run":{"max_turns":16,"turns_remaining":turns}});
        assert!(!notice_due(None, &json!({"run":{}})));
        assert!(notice_due(None, &facts(16)));
        assert!(!notice_due(Some(&facts(16)), &facts(15)));
        assert!(!notice_due(Some(&facts(16)), &facts(9)));
        assert!(notice_due(Some(&facts(16)), &facts(8)));
        assert!(!notice_due(Some(&facts(8)), &facts(7)));
        assert!(notice_due(Some(&facts(8)), &facts(4)));
        assert!(notice_due(Some(&facts(1)), &facts(0)));
        assert!(notice_due(Some(&facts(8)), &json!({"run":{}})));
        assert!(notice_due(Some(&facts(8)), &json!({"run":{"max_turns":24,"turns_remaining":16}})));
    }

    #[test]
    fn shared_and_incomplete_allowances_remain_visible() {
        let exact = json!({"run":{},"shared":{"max_total_tokens":1000,"remaining_tokens":800}});
        let uncertain = json!({"run":{},"shared":{"max_total_tokens":1000,"remaining_tokens_upper_bound":800}});
        assert!(notice_due(None, &exact));
        assert!(notice_due(Some(&exact), &uncertain));
        assert!(notice_due(Some(&uncertain), &exact));
        let exhausted = json!({"run":{},"shared":{"max_total_tokens":1000,"remaining_tokens":0}});
        assert!(notice_due(Some(&exact), &exhausted));
        assert!(notice_due(Some(&exact), &json!({"run":{}})));
    }
}
