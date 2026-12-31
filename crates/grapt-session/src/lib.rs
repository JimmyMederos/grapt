//! Session lifecycle projection.
//!
//! Measured semantics (frozen clone, 2026-08-08): `session.created.1` seeds
//! the row from its `info` object (including `time` — the table's
//! `time_created` is `info.time`, NOT the event row's `created` column, which
//! is 1ms later on the sampled row); `renamed`/`agent.selected`/
//! `model.selected`/`preset.selected` are last-write-wins updates. Model is
//! stored as a JSON object `{id, providerID, variant}`.

pub mod cleanup;
pub mod config_binding;
pub mod create;
mod deletion;
#[cfg(test)]
mod error_tests;
pub mod event;
pub mod execution;
mod fork_boundary;
pub mod history;
#[cfg(test)]
#[path = "../../../test-support/test_clock.rs"]
mod test_clock;
#[cfg(test)]
#[path = "../../../test-support/tmp_guard.rs"]
mod tmp_guard;
/// Durable input admission (the session inbox).
///
/// Law: pending rows contain UNPROMOTED work only; a promotion clears the
/// row in place (identity = the input's own MessageId, never re-keyed).
/// Measured on the frozen clone (2026-08-08): admitted events carry
/// `input.delivery`; all 887 real admissions are `steer` — `queue` delivery
/// is durably UNOBSERVED in real data (contract-legal, fixture-covered);
/// real `session.input.promoted.1` events carry NO scope field.
pub mod inbox {
    pub mod admission;
    pub mod event;
    pub mod fold;
    pub mod gateway;
    #[cfg(test)]
    mod native_mail_wake;
    pub mod operation_mail;
    pub mod promoted_read;

    pub use admission::InboxProjector;
    pub use admission::{
        is_question_input, question_record, AdmissionCoordinates, AdmitOutcome, AdmitRequest,
        CompactionAdmission, CompactionAdmitRequest, CompactionFailRequest, CompactionFailure,
        ExposedStore, Inbox, InboxError, InboxStore, InputAcceptance, NativeMailResume, OwnedStore,
        PendingCompaction, PendingInput, PromoteOutcome, PromoteScope, Promoted, PromotedInput,
        PromotedInputKind, PromotedMessage, QuestionWake, ReadOnlyStore, SeatMailWake, ShellWake,
        SyntheticAdmitRequest, UnreadAnswers, UserInputOptions, UserInputOrigin, WakeDisposition,
        Withdrawal, MAX_LOST_WAKES, QUESTION_RECORD, QUESTION_RESULT, SEAT_MAIL_WAKE, SHELL_RECORD,
    };
    pub use event::{InboxEvent, InboxEventError, OperationDeliverySettlement};
    pub use fold::{InboxFold, OperationDeliveryRow, PendingRow};
    pub use gateway::{
        InboxGateway, InboxGatewayOwner, InboxGatewayStartError, InboxSnapshotSource, LentInbox,
        ReadInbox, SnapshotInbox,
    };

    /// Canonical user image references, decoded by the admission owner.
    pub use admission::images::{references as user_image_references, ImageReferenceError};
}
pub mod instruction;
/// A turn a service stop cut short, and whether the service may continue it.
///
/// The record is the durable answer to "was this stop the user's decision or
/// the service's?" so that a later service can act on it without the process
/// that wrote it.
///
/// It is one durable notice kind, so its record lives with the notice reader
/// (`crate::notice`) that folds it.
pub mod interrupted_turn {
    pub use crate::notice::interrupted_turn::{
        interrupted_turns, pending_resume, record_interrupted_turn, InterruptedTurn, Resume,
        StoppedBy,
    };
    #[cfg(test)]
    mod tests;
}
pub mod lifecycle;
/// Typed bounded session-list projection, projector, and exact keyset query.
pub mod list {
    mod directory;
    mod keyset;
    mod projection;
    mod query;
    mod request;
    mod row;

    pub use projection::SessionListProjector;
    pub use query::SessionListStore;
    pub use request::{
        BoundaryKey, BoundedSearch, KeyDigest, NonNegativeMs, ParentFilter, SessionListBoundary,
        SessionListCriteria, SessionListDegradedRow, SessionListDirection, SessionListError,
        SessionListItem, SessionListKey, SessionListLimits, SessionListOrder, SessionListPage,
        SessionListProvenance, SessionListScope, MAX_PAGE_ROWS, MAX_PAGE_TEXT_BYTES,
        MAX_SEARCH_UTF8_BYTES,
    };
}
pub mod memory;
pub mod notice;
pub mod patch_receipt;
pub mod projection;
pub mod record;
pub mod rewind;
pub mod selection;
pub mod service_state;
pub mod shell;
pub mod store;
/// SQLite JSON expressions report malformed stored data through the query error.
mod stored_json {
    pub(crate) fn is_malformed(error: &rusqlite::Error) -> bool {
        matches!(error, rusqlite::Error::SqliteFailure(_, Some(detail)) if detail == "malformed JSON")
    }
}
#[cfg(feature = "subagent")]
/// Durable subagent operation domain.
///
/// A subagent operation is one KIND of the shared durable operation LAW: it has
/// a stable identity, an immutable owner route, typed lifecycle states, an
/// exactly-once delivery claim, and durable recovery. This module owns the
/// subagent payloads and their application service.
///
/// Correction (red-team B.2, fixture `waivers.json`): the operation is keyed by
/// [`grapt_types::SubagentOperationId`], distinct from the child
/// [`grapt_types::SessionId`], and records both. Domain terminality is
/// separate from delivery; a running operation from a dead runtime generation
/// settles `Cancelled(ProcessLoss)` and is never replayed. Delivery of a
/// background completion durably admits exactly one typed operation-delivery
/// fact on the parent through the inbox seam. It is never user speech and has
/// no steer/queue mode.
pub mod subagent {
    pub mod operation;
    pub mod service;

    #[cfg(test)]
    mod subagent_operation;

    pub use operation::{
        ArtifactBackedOutput, ClaimRoute, DeliveryClaim, DeliveryLimits, DeliverySettlement,
        OperationStatus, OutputVerificationError, SubagentAdmission, SubagentCancelReason,
        SubagentMode, SubagentTerminal,
    };
    pub use service::{
        AgentMessageReceipt, AgentMessageRequest, ChildOperation, ChildOperationContext,
        ChildOperationPage, ClaimOutcome, FollowupCancelReason, FollowupDecision, FollowupReceipt,
        FollowupRun, FollowupStart, FollowupState, SubagentError,
    };
}
pub mod terminal;
pub mod title;

pub use create::{
    create_session, SessionCreateError, SessionCreated, SessionSeed, MAX_SLUG_BYTES,
    MAX_TITLE_BYTES,
};
pub use event::{SessionEvent, SessionEventError};
pub use history::{
    AssistantMessage, CapturedContentItem, CommittedPosition, DurableToolCall, HistoryError,
    HistoryOmission, HistoryOmissionClass, HistoryReadError, HistoryRow, MessageContent,
    MessageHistory, SessionHistoryStore, SessionToolCallPage, StepTerminal, MAX_HISTORY_DATA_BYTES,
    MAX_HISTORY_ROWS, MAX_TOOL_CALL_PAGE_ROWS,
};
pub use lifecycle::{
    delete_session, delete_unmodified_session, finish_erasure, fork_session, fork_session_at_seq,
    fork_session_before_call, fork_session_before_call_at_location, fork_session_before_prompt,
    tombstone_session, ForkTurns, Owing, SessionDeleted, SessionForked, SessionLifecycleError,
};
pub use list::{
    BoundaryKey, BoundedSearch, KeyDigest, NonNegativeMs, ParentFilter, SessionListBoundary,
    SessionListCriteria, SessionListDegradedRow, SessionListDirection, SessionListError,
    SessionListItem, SessionListKey, SessionListLimits, SessionListOrder, SessionListPage,
    SessionListProjector, SessionListProvenance, SessionListScope, SessionListStore,
};
pub use projection::{SessionProjection, SessionRow};
pub use record::SessionRecord;
pub use store::{SessionStore, SessionStoreError};
