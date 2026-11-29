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
mod fold;
mod kinds;
mod model;
mod omission;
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
