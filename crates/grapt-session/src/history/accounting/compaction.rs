//! The summary provider call is a separate Physical Attempt, even on the same Step.
use super::AccountingError;
use crate::history::accounting_model::{
    AccountingAttempt, AccountingOperation, AccountingSnapshot, MAX_ACCOUNTING_ATTEMPTS,
};
use crate::history::model::CommittedPosition;
use grapt_store::event::compaction_call::{self, CallCoordinates, CallEnd, CallTarget};
use grapt_store::event::session_message;
use grapt_types::{AgentId, AttemptUsage, PhysicalAttemptId};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Calls(BTreeMap<PhysicalAttemptId, Call>);

#[derive(Default)]
struct Call {
    coordinates: Option<CallCoordinates>,
    target: Option<CallTarget>,
    opening: Option<CommittedPosition>,
    ended: Option<CallEnd>,
    usage: Vec<AttemptUsage>,
}

const KINDS: [&str; 3] = [
    "session.compaction.call.started",
    "session.compaction.call.usage",
    "session.compaction.call.ended",
];

pub(super) fn owns(kind: &str) -> bool {
    KINDS.iter().any(|name| {
        kind == *name
            || kind
                .strip_prefix(*name)
                .is_some_and(|suffix| suffix.starts_with('.'))
    })
}

impl Calls {
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn apply(
        &mut self,
        kind: &str,
        raw: &str,
        position: CommittedPosition,
    ) -> Result<PhysicalAttemptId, AccountingError> {
        let (name, version) = kind.rsplit_once('.').ok_or(AccountingError::Unsupported(
            "compaction call version absent",
        ))?;
        if version != "1" || !KINDS.contains(&name) {
            return Err(AccountingError::Unsupported(
                "unsupported compaction call version",
            ));
        }
        let value: Value = serde_json::from_str(raw).map_err(AccountingError::CompactionJson)?;
        let (attempt, coordinates, target, outcome) = match name {
            "session.compaction.call.started" => {
                let started = compaction_call::decode_started_with_target(&value)
                    .map_err(AccountingError::CompactionPayload)?;
                (
                    started.coordinates.attempt.clone(),
                    Some(started.coordinates),
                    started.target,
                    None,
                )
            }
            "session.compaction.call.ended" => {
                let (coordinates, outcome) = compaction_call::decode_ended(&value)
                    .map_err(AccountingError::CompactionPayload)?;
                (
                    coordinates.attempt.clone(),
                    Some(coordinates),
                    None,
                    Some(outcome),
                )
            }
            _ => {
                let fact = session_message::decode_observed(&value)?;
                let call = self.entry(fact.attempt().clone())?;
                if call.usage.len() == 64 {
                    return Err(AccountingError::Bound(
                        "a compaction call exceeds 64 usage observations",
                    ));
                }
                call.usage.push(fact.usage().clone());
                return Ok(fact.attempt().clone());
            }
        };
        let call = self.entry(attempt.clone())?;
        if let Some(existing) = &call.coordinates {
            if Some(existing) != coordinates.as_ref() {
                return Err(AccountingError::Conflict(
                    "compaction call coordinates conflict",
                ));
            }
        }
        if let Some(outcome) = outcome {
            if call.ended.is_some() {
                return Err(AccountingError::Conflict("compaction call ended twice"));
            }
            call.ended = Some(outcome);
        } else {
            if call.opening.is_some() || call.ended.is_some() {
                return Err(AccountingError::Conflict(
                    "compaction call opening is repeated or follows its end",
                ));
            }
            call.opening = Some(position);
            call.target = target;
        }
        call.coordinates = coordinates;
        Ok(attempt)
    }

    fn entry(&mut self, attempt: PhysicalAttemptId) -> Result<&mut Call, AccountingError> {
        if !self.0.contains_key(&attempt) && self.0.len() == MAX_ACCOUNTING_ATTEMPTS {
            return Err(AccountingError::AttemptBound(MAX_ACCOUNTING_ATTEMPTS));
        }
        Ok(self.0.entry(attempt).or_default())
    }

    pub(super) fn append_to(
        self,
        snapshot: &mut AccountingSnapshot,
    ) -> Result<(), AccountingError> {
        for (attempt, call) in self.0 {
            if snapshot.attempts.iter().any(|a| a.attempt == attempt) {
                return Err(AccountingError::Conflict(
                    "Physical Attempt appears in both assistant and compaction accounting",
                ));
            }
            let selection = call.target.and_then(|target| {
                Some(session_message::AssistantSelection::new(
                    AgentId::new("compaction")?,
                    target.provider,
                    target.model,
                    None,
                ))
            });
            snapshot.attempts.push(AccountingAttempt {
                attempt,
                terminal_observed: call.ended.is_some(),
                operation: AccountingOperation::Compaction,
                send_permitted: false,
                unbilled: false,
                request_cache: None,
                step: call.coordinates.map(|c| c.step),
                // Populated only when `session.compaction.call.started` recorded
                // its own provider and model; never invented from the coding Step.
                selection,
                usage: grapt_types::usage::reconcile_usage(&call.usage)?,
                opening: call.opening,
                first_block: None,
                step_terminal: None,
                completed_at: None,
            });
        }
        Ok(())
    }
}
