//! A session's message history is a deterministic fold over its durable facts.
//!
//! The fold preserves the exact content order, including text, reasoning,
//! tool calls, and opaque items. Replaying the same rows after a restart
//! produces the same history.
//!
//! Duplicate content ordinals, gaps in a message's content sequence, and
//! multiple terminal facts for the same step are reported as corruption.
//! Content whose opening fact was removed by compaction is counted as
//! omitted history.

pub mod accounting;
mod accounting_model;
pub mod compaction_eval;
mod fold;
mod kinds;
mod model;
/// The named gaps a fold leaves behind.
///
/// A durable writer is allowed to be wrong and the reader must still answer, so
/// a row this fold OWNS that cannot be decoded costs that one item and is
/// recorded here rather than refusing the whole transcript. A shorter read must
/// never be reported as a complete one, so every gap is carried with enough
/// evidence to find its writer and, when the payload still proves one, the
/// message it belonged to.
mod omission {
    /// Why one durable row or replay step could not be part of the fold.
    ///
    /// The class is coarse on purpose: it names what a reader can act on without
    /// repeating a decoder's message, and it stays a closed enum so a log line and
    /// a projection marker can never disagree about the same omission.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum HistoryOmissionClass {
        /// The row's kind or version could not be classified (a lost or malformed
        /// type suffix, a negative sequence).
        Unclassified,
        /// The row's payload did not decode as the contract its kind names.
        Undecodable,
        /// The row's data was withheld because it exceeded the read's byte bound.
        Oversized,
    }

    impl HistoryOmissionClass {
        /// The stable name a log line and a projection marker carry.
        pub fn name(self) -> &'static str {
            match self {
                Self::Unclassified => "unclassified",
                Self::Undecodable => "undecodable",
                Self::Oversized => "oversized",
            }
        }
    }

    /// One durable fact the fold left out, with enough evidence to find its
    /// writer. The sequence locates the row.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct HistoryOmission {
        pub seq: u64,
        pub kind: String,
        pub class: HistoryOmissionClass,
        /// The reason, for a server log only. Never displayed and never sent on the
        /// wire: it is a decoder's own text and can name internals.
        pub detail: String,
    }
}
mod read_contract;
mod store;

pub use fold::MessageHistory;
pub use kinds::OWNED_KINDS;
pub use model::{
    AssistantMessage, CapturedContentItem, CommittedPosition, DurableToolCall, HistoryError,
    HistoryRow, MessageContent, SessionToolCallPage, StepTerminal, MAX_TOOL_CALL_PAGE_ROWS,
};
pub use omission::{HistoryOmission, HistoryOmissionClass};
pub use read_contract::{HistoryReadError, MAX_HISTORY_DATA_BYTES, MAX_HISTORY_ROWS};
pub use store::SessionHistoryStore;

#[cfg(test)]
mod tests;
