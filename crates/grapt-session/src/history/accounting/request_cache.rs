//! Durable request diagnostics fold in admission order inside the same read snapshot.
use super::AccountingError;
use crate::history::accounting_model::{
    AccountingAttempt, AccountingOperation, AccountingRequest, AccountingSnapshot,
    MAX_ACCOUNTING_ATTEMPTS,
};
use grapt_store::event::request_cache;
use grapt_types::{request_cache::RequestHash, PhysicalAttemptId, StepNumber};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Requests {
    records: HashMap<PhysicalAttemptId, AccountingRequest>,
    last: Option<PhysicalAttemptId>,
    assistant_seqs: HashMap<PhysicalAttemptId, u64>,
}
pub(super) fn owns(kind: &str) -> bool {
    kind == request_cache::KIND
        || kind
            .strip_prefix(request_cache::KIND)
            .is_some_and(|suffix| suffix.starts_with('.'))
}
impl Requests {
    pub(super) fn step(&self, attempt: &PhysicalAttemptId) -> Option<StepNumber> {
        self.records.get(attempt).map(|request| request.fact.step)
    }

    pub(super) fn note_attempt(&mut self, attempt: &PhysicalAttemptId) {
        // A legacy or otherwise unrecorded request breaks adjacency. Never compare across it.
        if !self.records.contains_key(attempt) {
            self.last = None;
        }
    }

    pub(super) fn note_assistant_attempt(&mut self, attempt: &PhysicalAttemptId, seq: u64) {
        self.note_attempt(attempt);
        self.assistant_seqs
            .entry(attempt.clone())
            .and_modify(|existing| *existing = (*existing).min(seq))
            .or_insert(seq);
    }

    pub(super) fn apply(
        &mut self,
        kind: &str,
        raw: &str,
        seq: u64,
        at: i64,
    ) -> Result<(), AccountingError> {
        let version = match kind {
            "session.request.cache.1" => 1,
            "session.request.cache.2" => 2,
            _ => {
                return Err(AccountingError::Unsupported(
                    "unsupported request cache version",
                ));
            }
        };
        if raw.len() > request_cache::MAX_RECORD_BYTES {
            return Err(AccountingError::Bound("request cache record byte bound"));
        }
        let decoded = request_cache::decode_versioned(
            version,
            &serde_json::from_str::<Value>(raw).map_err(AccountingError::RequestCacheJson)?,
        )
        .map_err(AccountingError::RequestCachePayload)?;
        let fact = decoded.fact;
        if self.records.len() == MAX_ACCOUNTING_ATTEMPTS {
            return Err(AccountingError::Bound("request cache attempt bound"));
        }
        if self.records.contains_key(&fact.attempt) {
            return Err(AccountingError::Conflict("duplicate request cache attempt"));
        }
        let comparison = self
            .last
            .as_ref()
            .and_then(|id| self.records.get(id))
            .and_then(|previous| previous.fact.fingerprint.as_ref())
            .zip(fact.fingerprint.as_ref())
            .map(|(previous, current)| current.compare(previous));
        let attempt = fact.attempt.clone();
        self.records.insert(
            attempt.clone(),
            AccountingRequest {
                comparison,
                fact,
                boundary_reason: decoded.boundary_reason,
                wire_bytes: decoded.wire_bytes,
                stable_prefix_bytes: decoded.stable_prefix_bytes,
                seq,
                admitted_ms: at,
                previous_attempt: self.last.replace(attempt),
                previous_coding_attempt: None,
                coding_comparison: None,
            },
        );
        Ok(())
    }
    pub(super) fn attach(
        mut self,
        snapshot: &mut AccountingSnapshot,
    ) -> Result<(), AccountingError> {
        for attempt in &mut snapshot.attempts {
            if let Some(request) = self.records.remove(&attempt.attempt) {
                if attempt.step.is_some_and(|step| step != request.fact.step) {
                    return Err(AccountingError::Conflict(
                        "request cache Step conflicts with accounting",
                    ));
                }
                attempt.request_cache = Some(request);
            }
        }
        attach_coding_adjacency(&mut snapshot.attempts, &self.assistant_seqs);
        prove_retry_selections(&mut snapshot.attempts);
        Ok(())
    }
}

/// Track coding-to-coding adjacency independently of summary and cache-refresh
/// calls so cold compaction summaries never mask coding prefix continuity.
fn attach_coding_adjacency(
    attempts: &mut [AccountingAttempt],
    assistant_seqs: &HashMap<PhysicalAttemptId, u64>,
) {
    let mut coding: Vec<(u64, usize)> = attempts
        .iter()
        .enumerate()
        .filter(|(_, attempt)| attempt.operation == AccountingOperation::Assistant)
        .filter_map(|(index, attempt)| {
            let seq = attempt
                .request_cache
                .as_ref()
                .map(|r| r.seq)
                .or_else(|| attempt.opening.as_ref().map(|p| p.seq))
                .or_else(|| attempt.first_block.as_ref().map(|p| p.seq))
                .or_else(|| assistant_seqs.get(&attempt.attempt).copied())?;
            Some((seq, index))
        })
        .collect();
    coding.sort_by(|(seq_a, idx_a), (seq_b, idx_b)| {
        seq_a.cmp(seq_b).then_with(|| {
            attempts[*idx_a]
                .attempt
                .as_str()
                .cmp(attempts[*idx_b].attempt.as_str())
        })
    });

    let mut last_coding: Option<usize> = None;
    for (_, idx) in coding {
        if attempts[idx].request_cache.is_none() {
            last_coding = None;
            continue;
        }
        if let Some(prev_idx) = last_coding {
            let prev_id = attempts[prev_idx].attempt.clone();
            let comparison = attempts[prev_idx]
                .request_cache
                .as_ref()
                .and_then(|prev| prev.fact.fingerprint.as_ref())
                .zip(
                    attempts[idx]
                        .request_cache
                        .as_ref()
                        .and_then(|curr| curr.fact.fingerprint.as_ref()),
                )
                .map(|(prev_fp, curr_fp)| curr_fp.compare(prev_fp));
            if let Some(request) = attempts[idx].request_cache.as_mut() {
                request.previous_coding_attempt = Some(prev_id);
                request.coding_comparison = comparison;
            }
        }
        last_coding = Some(idx);
    }
}

/// A retry adds no message opening, so its model is not recorded. Its request
/// is: one sent to the same target as the attempt that opened the Step's
/// message went to the same model. A fallback names another target and stays
/// unproven.
fn prove_retry_selections(attempts: &mut [AccountingAttempt]) {
    let openings: HashMap<_, _> = attempts
        .iter()
        .filter_map(|attempt| {
            Some((
                (attempt.step?, target(attempt)?),
                attempt.selection.clone()?,
            ))
        })
        .collect();
    for attempt in attempts {
        let retried = attempt.operation == AccountingOperation::Assistant;
        if retried && attempt.selection.is_none() {
            let key = attempt.step.zip(target(attempt));
            attempt.selection = key.and_then(|key| openings.get(&key).cloned());
        }
    }
}

fn target(attempt: &AccountingAttempt) -> Option<RequestHash> {
    let fingerprint = attempt.request_cache.as_ref()?.fact.fingerprint.as_ref()?;
    Some(fingerprint.components().target)
}
