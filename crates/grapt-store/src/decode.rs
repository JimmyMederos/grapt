//! The store's durable-row decode, now a thin adapter over the accepted closed
//! decoder in `crate::event::legacy`.
//!
//! ## What changed and why
//!
//! This module used to own a SECOND, weaker v1 semantic decode: a raw-string
//! `EventKind { name: String, version }` with an open vocabulary, no closed-set
//! check, no known-name/unknown-version distinction and no data byte bound.
//! F2A's `F3_OBLIGATIONS.md` item 1 names thinning it as F3's first store edit,
//! and the start-of-lane checks measured exactly what the open parse admitted:
//!
//! ```text
//! ".1"                     ACCEPTED -> name = ""   (an EMPTY event name)
//! "..1"                    ACCEPTED -> name = "."
//! "session.imaginary.7"    ACCEPTED -> name = "session.imaginary"
//! ```
//!
//! All three are refused by the closed decoder with precise typed errors, and
//! the real kind still decodes. The consolidation is therefore a strict
//! tightening with no behaviour on the malformed side worth preserving. The
//! store-owned `EventKind` is DELETED rather than aliased: two public types with
//! one name in one workspace is a collision a reader cannot see.
//!
//! The event codec already owns this vocabulary, so this is a deletion
//! rather than a new dependency edge.
//!
//! ## Posture
//!
//! Every current store caller wants the REPLAY posture — an unknown kind is a
//! typed rejection, not a skip — so [`decode_row`] delegates to
//! [`crate::event::decode_for_replay`]. The read posture (`decode_for_read`,
//! which classifies an unknown kind as a cursor-advancing skip) is deliberately
//! NOT wired into the walk here: quarantine and the read/replay split at the
//! store layer are handled separately, and changing the walk's behaviour here would be a
//! semantic change outside this increment.

use crate::event::{LegacyDataLimit, LegacyDecodeError, LegacyEventRecord};
use grapt_types::{EventId, EventSeq, EventVersion, SessionId};
use serde_json::Value;

/// The byte bound every store decode applies before parsing.
///
/// Measured, not guessed: the largest durable payload in the frozen clone is
/// 4,316,520 bytes, and the accepted default sits above it.
const STORE_DATA_LIMIT: LegacyDataLimit = LegacyDataLimit::MEASURED_DEFAULT;

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    /// Every refusal the closed decoder can produce, carried verbatim.
    ///
    /// The variants are NOT re-spelled here. Re-stating them would let the two
    /// vocabularies drift apart again, which is the defect this module exists to
    /// remove.
    #[error("{0}")]
    Legacy(#[from] LegacyDecodeError),
    #[error("global form fact is invalid: {0}")]
    Form(&'static str),
    #[error("mail presentation is invalid: {0}")]
    MailPresentedBound(&'static str),
    #[error("mail presentation is invalid: {0}")]
    MailPresented(#[source] crate::event::mail_presented::MailPresentationError),
    #[error("mail presentation is invalid: {0}")]
    OperationMailPresented(
        #[source] crate::event::operation_mail_presented::OperationMailDecodeError,
    ),
    #[error("mail progress is invalid: {0}")]
    MailProgress(&'static str),
    #[error("mail progress is invalid: payload JSON")]
    MailProgressJson(#[source] serde_json::Error),
    #[error("mail progress is invalid: event identity")]
    MailProgressIdentity(#[source] grapt_types::IdError),
    #[error("mail progress is invalid: {0}")]
    MailProgressFact(#[source] crate::event::mail_progress::MailProgressError),
}

impl DecodeError {
    /// Whether a payload exceeded the store's bound before decoding.
    pub fn is_oversized_data(&self) -> bool {
        matches!(self, Self::Legacy(LegacyDecodeError::OversizedData { .. }))
    }
}

/// One decoded durable event with its derived identity hash.
///
/// `kind` is the accepted CLOSED [`crate::event::EventKind`]. There is no
/// store-owned kind type any more.
#[derive(Debug, Clone)]
pub struct DecodedEvent {
    pub id: EventId,
    pub aggregate_id: SessionId,
    pub seq: EventSeq,
    pub created_ms: i64,
    pub kind: crate::event::EventKind,
    pub data: Value,
    pub canonical_hash: String,
}

impl DecodedEvent {
    pub(in crate::persistence) fn from_legacy(record: LegacyEventRecord) -> Self {
        // The store carries the v1 SHA-256 digest as 64 hex digits.
        debug_assert_eq!(record.derived_identity_hash().len(), 64);
        let (id, aggregate_id, seq, created_ms, kind, data, canonical_hash) = record.into_parts();
        Self {
            id,
            aggregate_id,
            seq,
            created_ms,
            kind,
            data,
            canonical_hash,
        }
    }

    /// The durable event name, from the closed vocabulary.
    pub fn kind_name(&self) -> &'static str {
        self.kind.name()
    }

    /// The durable schema version, from the closed vocabulary.
    pub fn kind_version(&self) -> EventVersion {
        self.kind.version()
    }
}

/// Decodes one durable row for REPLAY. Every violation — unknown name, known
/// name at an unknown version, unversioned type, negative sequence, oversized
/// or unparseable data — is a typed rejection.
pub fn decode_row(
    id: &str,
    aggregate_id: &str,
    seq: i64,
    created_ms: i64,
    kind_raw: &str,
    data_raw: &str,
) -> Result<DecodedEvent, DecodeError> {
    if let Ok(kind) = crate::event::EventKind::parse(kind_raw) {
        if kind == crate::event::EventKind::SessionMailPresentedV1
            && data_raw.len() > crate::event::mail_presented::MAX_PRESENTATION_BYTES
        {
            return Err(DecodeError::MailPresentedBound(
                "presentation exceeds its bounded codec",
            ));
        }
        if kind.name() == crate::operation_mail::PRESENTED_KIND
            && data_raw.len() > crate::operation_mail::MAX_PRESENTATION_BYTES
        {
            return Err(DecodeError::MailPresentedBound(
                "operation mail presentation exceeds its codec bound",
            ));
        }
    }
    let record = crate::event::decode_for_replay(
        id,
        aggregate_id,
        seq,
        created_ms,
        kind_raw,
        data_raw,
        STORE_DATA_LIMIT,
    )?;
    if record.kind() == crate::event::EventKind::SessionMailPresentedV1 {
        crate::event::mail_presented::MailPresented::decode(record.data())
            .map_err(DecodeError::MailPresented)?;
    }
    // Every stored presentation decodes at the version its kind names.
    let kind = record.kind();
    if kind.name() == crate::operation_mail::PRESENTED_KIND {
        crate::operation_mail::OperationMailPresented::decode_at(
            kind.version().value(),
            record.data(),
        )
        .map_err(DecodeError::OperationMailPresented)?;
    }
    Ok(DecodedEvent::from_legacy(record))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_open_name_shapes_the_old_parse_admitted_are_now_refused() {
        for name in [".1", "..1", "session.imaginary.7"] {
            let result = decode_row("evt_a", "ses_a", 0, 0, name, "{}");
            assert!(
                matches!(
                    result,
                    Err(DecodeError::Legacy(LegacyDecodeError::Kind { .. }))
                ),
                "invalid durable event name {name:?} was expected to refuse, got {result:?}"
            );
        }
    }

    #[test]
    fn a_real_durable_kind_still_decodes() -> Result<(), DecodeError> {
        let event = decode_row("evt_a", "ses_a", 0, 0, "session.tool.success.1", "{}")?;
        assert_eq!(event.kind_name(), "session.tool.success");
        assert_eq!(event.kind_version().value(), 1);
        assert_eq!(event.seq, EventSeq::FIRST);
        Ok(())
    }

    #[test]
    fn a_known_name_at_an_unknown_version_is_refused_not_resolved() {
        // Separated from the unknown-NAME witness on purpose: the name here is
        // real, so only the version check can fire. A nearest-version fallback
        // would silently resolve this to v1 or v2.
        let out = decode_row("evt_a", "ses_a", 0, 0, "session.deleted.9", "{}");
        assert!(
            matches!(
                out,
                Err(DecodeError::Legacy(LegacyDecodeError::Kind { .. }))
            ),
            "a known name at an unknown version must refuse, got {out:?}"
        );
    }

    /// A whole message replays as version 1 with exactly the five fields
    /// every earlier binary reads; an excerpt replays only as version 2.
    #[test]
    fn mail_presentations_replay_only_at_their_own_version() -> Result<(), DecodeError> {
        let whole = r#"{"sessionID":"ses_a","inputID":"msg_a","sourceSeq":1,
            "attemptID":"attempt_a","step":1}"#;
        let excerpt = r#"{"sessionID":"ses_a","inputID":"msg_a","sourceSeq":1,
            "attemptID":"attempt_a","step":1,"excerptBytes":64,"readHistory":false}"#;
        let kind = |version: u32| format!("session.subagent-mail.presented.{version}");
        let full = decode_row("evt_a", "ses_a", 2, 0, &kind(1), whole)?;
        assert_eq!(full.kind_version().value(), 1);
        let part = decode_row("evt_b", "ses_a", 3, 0, &kind(2), excerpt)?;
        assert_eq!(
            (part.kind_name(), part.kind_version().value()),
            ("session.subagent-mail.presented", 2)
        );
        for (version, data) in [(1, excerpt), (2, whole)] {
            let out = decode_row("evt_c", "ses_a", 4, 0, &kind(version), data);
            assert!(
                matches!(out, Err(DecodeError::OperationMailPresented(_))),
                "version {version} decoded another version's fields: {out:?}"
            );
        }
        let oversized = format!(
            r#"{{"pad":"{}"}}"#,
            "x".repeat(crate::operation_mail::MAX_PRESENTATION_BYTES)
        );
        let out = decode_row("evt_d", "ses_a", 5, 0, &kind(2), &oversized);
        assert!(
            matches!(out, Err(DecodeError::MailPresentedBound(_))),
            "{out:?}"
        );
        Ok(())
    }

    #[test]
    fn a_negative_sequence_is_refused() {
        let out = decode_row("evt_a", "ses_a", -5, 0, "session.tool.success.1", "{}");
        assert!(
            matches!(
                out,
                Err(DecodeError::Legacy(
                    LegacyDecodeError::NegativeSequence { .. }
                ))
            ),
            "a negative durable sequence must refuse, got {out:?}"
        );
    }

    #[test]
    fn unparseable_data_is_refused() {
        let kind = "session.tool.success.1";
        let out = decode_row("evt_a", "ses_a", 0, 0, kind, "{not json");
        assert!(
            matches!(
                out,
                Err(DecodeError::Legacy(LegacyDecodeError::Data { .. }))
            ),
            "unparseable data must refuse, got {out:?}"
        );
    }

    #[test]
    fn the_store_applies_the_measured_byte_bound() {
        // The bound is part of the posture this module now inherits; without it
        // the store would parse an arbitrarily large payload before deciding.
        let huge = format!("\"{}\"", "x".repeat(STORE_DATA_LIMIT.max_data_bytes() + 1));
        let out = decode_row("evt_a", "ses_a", 0, 0, "session.tool.success.1", &huge);
        assert!(
            matches!(
                out,
                Err(DecodeError::Legacy(LegacyDecodeError::OversizedData { .. }))
            ),
            "data over the measured bound must refuse before parsing, got {out:?}"
        );
    }

    #[test]
    fn noncanonical_presentation_versions_enforce_the_byte_ceiling() {
        let op_padded = " ".repeat(crate::operation_mail::MAX_PRESENTATION_BYTES + 1);
        let mail_padded = " ".repeat(crate::event::mail_presented::MAX_PRESENTATION_BYTES + 1);
        for (kind, payload) in [
            ("session.subagent-mail.presented.02", op_padded.as_str()),
            ("session.subagent-mail.presented.+2", op_padded.as_str()),
            ("session.subagent-mail.presented.01", op_padded.as_str()),
            ("session.mail.presented.01", mail_padded.as_str()),
        ] {
            let out = decode_row("evt_a", "ses_a", 0, 0, kind, payload);
            assert!(
                matches!(out, Err(DecodeError::MailPresentedBound(_))),
                "{kind} must enforce the presentation byte bound, got {out:?}"
            );
        }
    }
}
