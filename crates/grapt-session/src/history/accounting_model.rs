//! The bounded accounting projection and its inputs.
use super::model::{CommittedPosition, StepTerminal};
use grapt_store::event::{request_cache::RequestCacheFact, session_message};
use grapt_types::{MoneyUsd, PhysicalAttemptId, SessionId, StepNumber};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AccountingOperation {
    Assistant,
    Compaction,
    /// A read that kept a Session's prompt cached. One whose usage
    /// never arrived billed at most `ceiling`, when the model had a catalog price.
    CacheRefresh {
        ceiling: Option<MoneyUsd>,
    },
    Unknown,
}

// A producer day can exceed 256 calls. Keep the complete read bounded, with at
// most 65 keyset pages inside Store's unchanged 128-statement snapshot budget.
pub const MAX_ACCOUNTING_ROWS: usize = 65_536;
pub const MAX_ACCOUNTING_ATTEMPTS: usize = 8192;
pub const MAX_ACCOUNTING_BYTES: usize = 64 * 1024 * 1024;
pub(super) const ROW_BYTES: usize = 65536;

#[derive(Debug)]
pub struct AccountingAttempt {
    pub attempt: PhysicalAttemptId,
    pub request_cache: Option<AccountingRequest>,
    pub operation: AccountingOperation,
    pub send_permitted: bool,
    /// The provider refused this attempt before its model ran.
    pub unbilled: bool,
    pub terminal_observed: bool,
    pub step: Option<StepNumber>,
    pub selection: Option<session_message::AssistantSelection>,
    pub usage: grapt_types::ReconciledUsage,
    pub opening: Option<CommittedPosition>,
    pub first_block: Option<CommittedPosition>,
    pub step_terminal: Option<StepTerminal>,
    pub completed_at: Option<grapt_store::event::session_step_observed::CompletionObservedAt>,
}

#[derive(Debug)]
pub struct AccountingSnapshot {
    pub session: SessionId,
    pub last_seq: Option<u64>,
    pub events_read: usize,
    pub bytes_read: usize,
    pub enumeration_complete: bool,
    pub operational_coverage_complete: bool,
    pub attempts: Vec<AccountingAttempt>,
}

#[derive(Debug)]
pub struct AccountingRequest {
    pub fact: RequestCacheFact,
    pub boundary_reason: Option<grapt_types::request_cache::PrefixBoundaryReason>,
    pub wire_bytes: Option<u64>,
    pub stable_prefix_bytes: Option<u64>,
    pub compiler_mode: Option<grapt_types::request_cache::ContextCompilerMode>,
    /// Where this attempt's own admission stands in the Session.
    pub seq: u64,
    pub admitted_ms: i64,
    pub previous_attempt: Option<PhysicalAttemptId>,
    pub comparison: Option<grapt_types::request_cache::RequestCacheComparison>,
    /// Preceding coding (`Assistant`) attempt, ignoring cold summary/refresh calls.
    pub previous_coding_attempt: Option<PhysicalAttemptId>,
    pub coding_comparison: Option<grapt_types::request_cache::RequestCacheComparison>,
}
