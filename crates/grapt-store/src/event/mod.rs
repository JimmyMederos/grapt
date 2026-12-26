//! Durable event definitions, versions, canonical encoding, and hashing.
//! Codecs here operate on values. The store owns persistence and I/O.
//!
//! The v1 canonical kernel's law source is
//! `fixtures/rust-reconstruction/DB_EVIDENCE_D1_2026-08-08.md` §4, validated
//! against all 69,740 real event `data` blobs on the frozen clone (0 parse
//! failures, 0 idempotence failures, 0 ordering divergences). Those hashes
//! DEFINE Rust-era identity for imported v1 events; the oracle engine has no
//! hash column (its replay identity is deep equality) — a deliberate,
//! disclosed correction, not parity.

use grapt_types::SessionId;

pub mod cache_refresh;
pub mod canonical;
pub mod compaction_call;
mod fields;
pub mod kind;
pub mod legacy;
pub mod session_compaction;
pub mod session_message;
pub mod session_patch;
pub mod session_revert;
pub mod session_step_ended;
pub mod session_step_failed;
pub mod session_step_observed;
pub mod session_terminal;
pub mod session_tool_identity;
pub mod session_tool_nested;
pub mod session_tool_projection;
pub mod session_tool_terminal;

pub use canonical::{canonical_hash_hex, canonical_string};
/// The aggregate a durable event belongs to. Closed: the legacy log is
/// sessions only (305 of 305 measured), and every other family keeps its own
/// `WriterEpoch` and `EventSeq` fencing. A further family enters only under review, where every consumer match
/// breaks until it decides what the new family means.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AggregateId {
    Session(SessionId),
    Form(grapt_types::FormId),
    Mail(grapt_types::remote_mail::MailStreamId),
}
pub use kind::{EventKind, KindError, KindProvenance};
pub use legacy::{
    decode_for_read, decode_for_replay, LegacyDataLimit, LegacyDecodeError, LegacyEventRecord,
    ReadOutcome,
};
pub use session_compaction::{decode, encode, PayloadError};

pub mod mail_presented;
pub mod operation_mail_presented;
pub mod request_context;

pub mod agent_message;
pub mod mail_progress;

pub mod request_cache;
