//! The durable identity of each provider tool call in one attempt.
//!
//! A provider's call id is unique only within its own response. A local
//! server, or a second provider after a model switch, may issue an id an
//! earlier turn of the Session already recorded. Recording it again would
//! give one durable identity two calls, and every later history read would
//! refuse the Session. So the first time an attempt sees a provider id, it
//! asks the owner whether the Session already names it; if so, every fragment
//! of that call carries `{id}_{attempt}` instead, which no earlier attempt
//! can have issued. Calls and their outputs are replayed under the durable
//! identity, so the provider still sees each call paired with its output.
use std::collections::BTreeMap;

use grapt_types::{PhysicalAttemptId, ToolCallId};

use crate::owner::{AttemptOwner, OwnerError};

/// The most identities tried for one call before the attempt fails.
const MAX_CANDIDATES: u32 = 8;

#[derive(Debug, Default)]
pub(super) struct CallIdentities {
    /// Provider id to the durable identity this attempt gave it.
    durable: BTreeMap<String, ToolCallId>,
}

impl CallIdentities {
    /// Replace `call` with its durable identity, choosing one on first sight.
    pub(super) async fn assign<O: AttemptOwner>(
        &mut self,
        call: &mut ToolCallId,
        attempt: &PhysicalAttemptId,
        owner: &mut O,
    ) -> Result<(), OwnerError> {
        if let Some(durable) = self.durable.get(call.as_str()) {
            *call = durable.clone();
            return Ok(());
        }
        let provider = call.as_str().to_owned();
        let mut candidate = call.clone();
        for tried in 1..=MAX_CANDIDATES {
            let held = self.durable.values().any(|held| *held == candidate);
            if !held && !owner.call_recorded(&candidate).await? {
                self.durable.insert(provider, candidate.clone());
                *call = candidate;
                return Ok(());
            }
            let suffix = match tried {
                1 => attempt.as_str().to_owned(),
                _ => format!("{}_{tried}", attempt.as_str()),
            };
            candidate =
                ToolCallId::new(format!("{provider}_{suffix}")).ok_or_else(|| OwnerError {
                    reason: "a tool call identity could not be formed".into(),
                })?;
        }
        Err(OwnerError {
            reason: format!(
                "provider call {provider} collides with {MAX_CANDIDATES} recorded identities"
            ),
        })
    }
}
