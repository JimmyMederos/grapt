//! The durable identity of each provider tool call in one attempt.
//!
//! A provider's call id is unique only within its own response. A local
//! server, or a second provider after a model switch, may issue an id an
//! earlier turn of the Session already recorded. Recording it again would
//! give one durable identity two calls, and every later history read would
//! refuse the Session. So the first time an attempt sees a provider id, it
//! checks its portability and asks the owner whether the Session already
//! names it. Every fragment of a reused or nonportable id carries its
//! replacement, so replay keeps each call paired with its output.
//!
//! A local call may be replayed to whichever provider the Session uses next,
//! so it keeps to what every one of them accepts: at most [`MAX_ID_BYTES`]
//! characters of `[A-Za-z0-9_-]`. It is the provider id, shortened if need
//! be, then `_` and a short tag derived from the attempt, which no earlier
//! attempt can share; a numbered tag follows only if that one is taken.
use std::collections::BTreeMap;

use grapt_types::{PhysicalAttemptId, ToolCallId};

use crate::owner::{AttemptOwner, OwnerError};

/// The most identities tried for one call before the attempt fails.
const MAX_CANDIDATES: u32 = 64;
/// The longest identity a call is given: the shortest tool call id
/// bound among the providers a Session can switch to.
const MAX_ID_BYTES: usize = 40;

#[derive(Debug, Default)]
pub(super) struct CallIdentities {
    /// Provider id to the durable identity this attempt gave it.
    durable: BTreeMap<ToolCallId, ToolCallId>,
}

impl CallIdentities {
    /// Find or assign the durable identity of a provider call.
    pub(super) async fn assign<O: AttemptOwner>(
        &mut self,
        provider: &ToolCallId,
        hosted: bool,
        attempt: &PhysicalAttemptId,
        owner: &mut O,
    ) -> Result<ToolCallId, OwnerError> {
        if let Some(durable) = self.durable.get(provider) {
            return Ok(durable.clone());
        }
        let raw = provider.as_str();
        let portable = raw.len() <= MAX_ID_BYTES
            && raw
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
        let tag = attempt_tag(attempt);
        // Native hosted replay is scoped to its provider and carries that
        // provider's item ID, which need not fit function-call wire limits.
        let first_rename = u32::from(hosted || portable);
        for tried in 0..MAX_CANDIDATES {
            let candidate = if tried < first_rename {
                provider.clone()
            } else if tried == first_rename {
                renamed(raw, &tag)?
            } else {
                renamed(raw, &format!("{tag}{tried}"))?
            };
            let held = self.durable.values().any(|held| *held == candidate);
            if !held && !owner.call_recorded(&candidate).await? {
                self.durable.insert(provider.clone(), candidate.clone());
                return Ok(candidate);
            }
        }
        Err(OwnerError {
            reason: format!(
                "provider call {provider} collides with {MAX_CANDIDATES} recorded identities"
            ),
        })
    }
}

/// `provider`'s valid characters, shortened so `_{tag}` fits the bound.
fn renamed(provider: &str, tag: &str) -> Result<ToolCallId, OwnerError> {
    let room = MAX_ID_BYTES.saturating_sub(tag.len() + 1);
    let mut stem: String = provider
        .chars()
        .map(|character| match character {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '_' | '-' => character,
            _ => '_',
        })
        .take(room)
        .collect();
    if stem.is_empty() {
        stem.push_str("call");
    }
    ToolCallId::new(format!("{stem}_{tag}")).ok_or_else(|| OwnerError {
        reason: "a tool call identity could not be formed".into(),
    })
}

/// Eight base-36 characters of the attempt id's FNV-1a hash: short, and
/// different for every attempt the Session records.
fn attempt_tag(attempt: &PhysicalAttemptId) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in attempt.as_str().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mut tag = String::with_capacity(8);
    for _ in 0..8 {
        let digit = u8::try_from(hash % 36).unwrap_or(0);
        tag.push(char::from(if digit < 10 {
            b'0' + digit
        } else {
            b'a' + digit - 10
        }));
        hash /= 36;
    }
    tag
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_renamed_call_keeps_to_every_providers_id_bound() -> Result<(), OwnerError> {
        let attempt = PhysicalAttemptId::new("a".repeat(48)).ok_or(OwnerError {
            reason: "attempt".into(),
        })?;
        let tag = attempt_tag(&attempt);
        for provider in [
            "call_0",
            "toolu_01A09q90qw90lq917835lq9",
            &"x.y:z".repeat(20),
        ] {
            for tag in [tag.clone(), format!("{tag}64")] {
                let id = renamed(provider, &tag)?;
                assert!(id.as_str().len() <= MAX_ID_BYTES, "{id}");
                assert!(id
                    .as_str()
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'));
            }
        }
        Ok(())
    }
}
