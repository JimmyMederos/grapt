//! The typed facts and projection returned by Session history.
use grapt_store::event::session_message;
use grapt_types::{
    ArtifactRef, CaptureDisposition, EventId, MessageId, NormalizedContentItem,
    NormalizedContentSequence, PhysicalAttemptId, ProviderCompletionDisposition,
    RecordedAttemptUsage, StepNumber, StepTerminalReason, ToolCallId,
};
use serde_json::Value;

/// One Step's durable terminal, as the fold read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepTerminal {
    Ended {
        completion: ProviderCompletionDisposition,
    },
    Failed {
        reason: StepTerminalReason,
    },
}

/// Exact durable coordinates carried by the typed Session projection.
///
/// Product/API code consumes this value instead of querying the event table
/// for `MAX(seq)` or the newest mutable row. It is optional only on the pure
/// in-memory [`MessageHistory::apply`] seam used by language-neutral fold
/// fixtures; reads from [`SessionHistoryStore`] always populate it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommittedPosition {
    pub event: EventId,
    pub seq: u64,
    pub created_ms: i64,
}

/// One durable content item, with the disposition of its capture.
///
/// The two travel together in ONE ordered vector. Holding the dispositions in a
/// second array indexed by position would be the parallel-per-kind-array shape
/// the supersession matrix corrects, one level down: the arrays could drift and
/// nothing in the type would notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedContentItem {
    pub item: NormalizedContentItem,
    /// Whether the referenced bytes are the whole value or a bounded prefix.
    /// A projection that presented a truncated capture as the whole value is
    /// the defect this exists to prevent.
    pub disposition: CaptureDisposition,
    /// The commit that appended this exact item. Never inferred from the
    /// message opening or from whatever row happens to be newest later.
    pub committed: Option<CommittedPosition>,
}

/// Maximum durable tool-call rows one continuation read owns (SC-REL-03).
///
/// The query observes one extra row so the first over-bound call is evidence,
/// never an inference from a full page.
///
/// Raised from 128 so that a coding Session compacts on tokens, not on its
/// call count (SC-COMPACT-01); the product's structural probe mirrors it.
pub const MAX_TOOL_CALL_PAGE_ROWS: usize = grapt_store::session_event_queries::batch::MAX_ROWS;

/// One tool call decoded by the Session-owned bounded read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DurableToolCall {
    pub(super) message: MessageId,
    pub(super) call: ToolCallId,
    pub(super) payload: ArtifactRef,
    pub(super) disposition: CaptureDisposition,
    pub(super) committed: CommittedPosition,
}

impl DurableToolCall {
    pub fn message(&self) -> &MessageId {
        &self.message
    }

    pub fn call(&self) -> &ToolCallId {
        &self.call
    }

    pub fn payload(&self) -> &ArtifactRef {
        &self.payload
    }

    pub fn disposition(&self) -> CaptureDisposition {
        self.disposition
    }

    pub fn committed(&self) -> &CommittedPosition {
        &self.committed
    }
}

/// Complete bounded page of durable tool calls for one Session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionToolCallPage {
    pub(super) rows: Vec<DurableToolCall>,
}

impl SessionToolCallPage {
    pub fn rows(&self) -> &[DurableToolCall] {
        &self.rows
    }
}

/// One message's ordered content.
///
/// Built by one constructor from one sorted vector, so the items and the
/// validated sequence cannot disagree about order or length.
#[derive(Debug, Clone, PartialEq)]
pub struct MessageContent {
    items: Vec<CapturedContentItem>,
    sequence: NormalizedContentSequence,
}

impl MessageContent {
    /// Refuses unless the ordinals form a dense sequence from
    /// [`ContentOrdinal::FIRST`] — the check belongs to
    /// [`NormalizedContentSequence`], and this type does not get a second
    /// opinion about it.
    pub(super) fn new(items: Vec<CapturedContentItem>) -> Option<Self> {
        let sequence =
            NormalizedContentSequence::new(items.iter().map(|held| held.item.clone()).collect())?;
        Some(Self { items, sequence })
    }

    /// Every item in ordinal order, each with its capture disposition.
    pub fn items(&self) -> &[CapturedContentItem] {
        &self.items
    }

    /// The ratified ordered sequence, for a consumer that needs exactly that.
    pub fn sequence(&self) -> &NormalizedContentSequence {
        &self.sequence
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// True when every item's bytes are complete within their capture bound.
    ///
    /// Carried as a question a caller can ask rather than left to be derived,
    /// because "was any of this truncated" is the question a transcript reader
    /// actually has, and deriving it at each call site is where one site
    /// forgets.
    pub fn is_complete(&self) -> bool {
        self.items.iter().all(|held| held.disposition.is_complete())
    }
}

/// One assistant message, with its ordered content.
///
/// `content` is `None` while the message has no items at all — an opened
/// message that produced nothing is a real state and is not the same as a
/// message with an empty sequence, which [`NormalizedContentSequence`] does
/// not represent.
#[derive(Debug, Clone, PartialEq)]
pub struct AssistantMessage {
    pub selection: Option<session_message::AssistantSelection>,
    pub message: MessageId,
    pub attempt: PhysicalAttemptId,
    pub step: StepNumber,
    /// Position in the durable log, so a caller can page without inventing an
    /// order the fold did not observe.
    pub opened_at_seq: u64,
    /// Exact opening commit when read from the durable store.
    pub opened: Option<CommittedPosition>,
    pub content: Option<MessageContent>,
    /// The Step's one terminal, once it has settled. `None` is an unsettled
    /// Step, never a success.
    pub terminal: Option<StepTerminal>,
    /// Exact Step-terminal commit, separate from any later admitted input.
    pub terminal_committed: Option<CommittedPosition>,
    /// Actual v3 settlement observation, separate from reserved event identity.
    pub completed_at: Option<grapt_store::event::session_step_observed::CompletionObservedAt>,
    /// The attempt whose blocks last contributed to this message (the opening
    /// attempt if no block exists). Distinct from the original opening attempt
    /// when a pre-visibility retry reused the Step's message identity.
    pub usage_attempt: PhysicalAttemptId,
    /// Every typed observation for `usage_attempt`, in
    /// durable order. Absent fields remain absent; callers decide how later
    /// phases reconcile rather than asking product SQL to coerce them to zero.
    pub usage: Vec<RecordedAttemptUsage>,
    /// Latest timestamp among this message's typed opening/content/usage/
    /// terminal facts. `None` on pure fold fixtures with no commit metadata.
    pub updated_ms: Option<i64>,
    /// Latest exact commit among this message's typed facts. This deliberately
    /// excludes later input admission: product interruption projection can
    /// bind to the interrupted attempt without asking for the Session's
    /// mutable newest row.
    pub updated: Option<CommittedPosition>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum HistoryError {
    /// A row this fold owns did not decode.
    ///
    /// The reason is an owned string rather than a nested payload error
    /// because this fold reads THREE payload contracts, each with its own
    /// error type. Carrying all three as separate variants would make a
    /// consumer match on which crate spelled the failure; carrying one as a
    /// `&'static str` would require leaking the other two's messages. The row
    /// coordinates — which kind, which sequence — are the part a reader acts
    /// on, and they stay typed.
    #[error("{kind} at seq {seq} has an undecodable payload: {reason}")]
    Payload {
        kind: &'static str,
        seq: u64,
        reason: String,
    },
    /// Two facts that cannot both be true of one transcript: an attempt bound
    /// to two messages, a completion observed before its message opened. This
    /// is not a decoder failure, so it keeps refusing the read instead of
    /// degrading to an omission.
    #[error("{kind} at seq {seq} contradicts the folded transcript: {reason}")]
    Contradiction {
        kind: &'static str,
        seq: u64,
        reason: String,
    },
    #[error("message {message} has two content items at ordinal {ordinal}")]
    DuplicateOrdinal { message: String, ordinal: u64 },
    #[error(
        "message {message} content ordinals are not a dense sequence from zero; \
         the log cannot be read as one ordered content sequence"
    )]
    SparseContent { message: String },
    #[error(
        "step {step} has a second durable terminal at seq {seq}: a Step has one \
         and only one"
    )]
    ResurrectedTerminal { step: u32, seq: u64 },
    #[error("message {message} was opened twice; the second opening is at seq {seq}")]
    ReopenedMessage { message: String, seq: u64 },
}

/// One durable row, reduced to what the fold consumes.
///
/// Borrowed rather than owned: the fold does not need the event's canonical
/// bytes, its aggregate or its writer epoch, and taking them would let a caller
/// believe this type is the durable event.
#[derive(Debug, Clone, Copy)]
pub struct HistoryRow<'a> {
    pub seq: u64,
    pub kind_name: &'a str,
    pub kind_version: u32,
    pub data: &'a Value,
}
