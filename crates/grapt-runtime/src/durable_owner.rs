//! The production [`AttemptOwner`]: the seam where a Step's normalized
//! fragments become the Session's durable assistant message.
//!
//! The owner commits durable facts and their projections in order before
//! sending live notifications. It commits exactly one terminal fact per step
//! with its projection. Text, reasoning, and input deltas may be live-only.
//! Close and terminal facts preserve a replayable projection.
//!
//! # What existed before this, and why it was not enough
//!
//! [`DurableFact`] carries its own warning: it is
//! "PROVISIONAL SHAPE — not a durable schema". Until this module there was no
//! production implementor of [`AttemptOwner`] at all — only
//! [`RecordingOwner`](crate::owner::RecordingOwner) for witnesses and a
//! store-backed double inside the session-application tests that appended every
//! fact under one borrowed kind string. So a Step's text, reasoning and usage
//! reached the owner and stopped there. This module is the other half: it maps
//! the provisional vocabulary onto the durable one.
//!
//! # One message per Step, committed before provider I/O
//!
//! The first admitted attempt commits the assistant opening before the provider
//! reader starts. Later attempts reuse that Step's identity, including retries
//! before visible output. An empty or failed response therefore still has a
//! replayable opening; live consumers never need a speculative message identity.
//!
//! Because it is held in the owner and the owner runs in ONE serialized loop,
//! the stamping is serialized by construction rather than by a lock: there is
//! no second writer that could interleave an ordinal.
//!
//! # Deltas accumulate to a BOUND, then close into one item
//!
//! A text or reasoning block emits many deltas and closes once. One durable
//! item per delta would put stream chatter in canonical history; one item per
//! BLOCK is the replayable projection the contract asks for. The accumulator is
//! bounded by [`MAX_BLOCK_CAPTURE_BYTES`] and a block that exceeds it is
//! captured truncated at the boundary — a typed
//! [`CaptureDisposition::TruncatedAtBoundary`], never a silent trim and never
//! an unbounded `String`.
//!
//! # What this owner deliberately does NOT write
//!
//! * **Attempt terminals.** `AttemptEnded`/`AttemptFailed` are attempt-level
//!   facts and their durable home is the operational attempt receipt, which
//!   `grapt-store` already owns through its own lifecycle. Writing them here
//!   would be a second route to a record another owner settles.
//! * **The attempt-start fact.** Same reason.
//! * **Live notification.** [`AttemptOwner::notify`] hands committed facts to
//!   an injected sink and nothing else; a bounded lossy fanout is the event
//!   feed's business, downstream of this lane.

use std::sync::Arc;

use grapt_provider::{AttemptFragment, NormalizedFinish, TokenUsage};
use grapt_session::inbox::InboxGateway;
use grapt_session::CommittedPosition;
use grapt_store::artifact::{ArtifactKind, ArtifactStore, CaptureBound, Sensitivity};
use grapt_store::event::session_message::{
    AssistantMessageOpenedFact, ContentAppendedFact, ContentBlockKind, ContentBlockOpenedFact,
    UsageObservedFact,
};
use grapt_store::event::session_step_ended::StepEndedFact;
use grapt_store::event::session_step_failed::StepFailedFact;
use grapt_store::event::session_tool_terminal::ToolTerminalFact;
use grapt_store::event::AggregateId;
use grapt_store::gateway::{Durability, WriteFailure};
use grapt_store::{EventStore, FencedWriter, GovernedTransaction, WriteError};
use grapt_types::{
    AttemptUsage, CaptureDisposition, ClockAuthority, ContentKind, ContentOrdinal, EventId,
    IdAuthority, MessageId, NormalizedContentItem, PhysicalAttemptId, StepNumber, ToolCallId,
    UsageObservationPhase,
};

use crate::owner::{AttemptOwner, DurableFact, Observation, OwnerError, ToolOutcome};
use crate::session_writer::{SessionWriter, SessionWriterError};

/// The hard pre-allocation bound on ONE text or reasoning block's capture.
///
/// Named, not guessed at a call site. One MiB: a block is several deltas by
/// construction, and the bound must stay above the product's 256 KiB public
/// content bound so ordinary long output is captured whole. It is its own
/// literal, not a multiple of the coalesced-delta ceiling: that ceiling is
/// sized to one live event, and shrinking it must not shrink what a block may
/// capture.
pub const MAX_BLOCK_CAPTURE_BYTES: u64 = 1024 * 1024;

/// The working-set buffer one capture allocates. Independent of the ceiling
/// above: a large block still costs one small buffer.
pub const BLOCK_CAPTURE_BUFFER_BYTES: usize = 64 * 1024;

/// The hard bound on one tool call's captured input.
pub const MAX_TOOL_INPUT_CAPTURE_BYTES: u64 = 256 * 1024;

/// The most finished reasoning, replay bytes included, an attempt may hold
/// uncommitted before it has visible output. Past it the held reasoning is
/// committed, and the attempt counts as visible: its retry would no longer be
/// built from the same history.
pub const MAX_HELD_REASONING_BYTES: u64 = MAX_BLOCK_CAPTURE_BYTES;

/// The most finished reasoning blocks an attempt may hold, under the same
/// rule. The live projection holds at most as many awaiting their capture.
pub const MAX_HELD_REASONING_BLOCKS: usize = 16;

#[derive(Debug, thiserror::Error)]
pub enum DurableOwnerError {
    #[error("the identity authority produced an unusable {what} token")]
    Identity { what: &'static str },
    #[error(transparent)]
    Election(#[from] SessionWriterError),
}

/// Where a committed fact is offered after its transaction commits.
///
/// Injected rather than assumed: this owner must not decide what live delivery
/// means, and a sink that did nothing would be indistinguishable from a
/// forgotten call. The trait makes the absence a CHOICE a caller states.
pub trait CommittedFactSink: std::fmt::Debug + Send {
    fn offer(&mut self, fact: &DurableFact);

    /// Optional typed content notices, synchronous and strictly after commit.
    /// Coordinates come from the append result, never from a subsequent lookup
    /// by a normalized ordinal (which a legal stream may reuse after close).
    fn content_opened(&mut self, _position: &CommittedPosition, _fact: &ContentBlockOpenedFact) {}
    fn content_captured(&mut self, _position: &CommittedPosition, _fact: &ContentAppendedFact) {}
    fn assistant_opened(
        &mut self,
        _selection: Option<&grapt_store::event::session_message::AssistantSelection>,
    ) {
    }
    fn step_began(&mut self, _step: StepNumber) {}
    fn step_settled(&mut self, _position: &CommittedPosition, _fact: &DurableFact) {}
    /// The failed attempt's open blocks were discarded uncommitted; the Step
    /// retries. A live projection of them is now stale.
    fn open_blocks_discarded(&mut self) {}
    /// The provider's stream is alive but has sent nothing to commit.
    fn provider_alive(&mut self) {}
}

/// A sink that drops every offer, for a caller with no live subscriber.
#[derive(Debug, Default)]
pub struct NoLiveSubscribers;

impl CommittedFactSink for NoLiveSubscribers {
    fn offer(&mut self, _fact: &DurableFact) {}
}

mod checkpoint;
mod content;
mod hosted;
mod lifecycle;
mod nested;
mod persistence;
mod resume;
mod tool_input;
pub use tool_input::CallProjector;

// Re-exported rather than merely `pub mod`: the resumption vocabulary is part
// of this module's public surface and moving it to its own file is a layout
// decision, not a contract change. A caller's path is unchanged.
pub use resume::{
    ContinuationAuthority, PriorAttempt, ProcessLossReconciliation, ResumeRefused, ResumedMessage,
};

/// An open text or reasoning block, accumulating toward one durable item.
#[derive(Debug)]
struct OpenBlock {
    kind: ContentKind,
    text: String,
    /// Bytes the block produced BEYOND the capture bound. Non-zero means the
    /// item settles as truncated at the boundary.
    dropped: u64,
    /// The text block's last durable checkpoint (CLAIM-2).
    checkpoint: checkpoint::Checkpointed,
}

/// A finished reasoning block held until its attempt shows visible output or
/// settles (SC-REL-02c): a retried attempt's finished reasoning is discarded.
#[derive(Debug)]
struct HeldReasoning {
    block: OpenBlock,
    replay: Option<Vec<u8>>,
}

impl HeldReasoning {
    fn bytes(&self) -> u64 {
        (self.block.text.len() + self.replay.as_ref().map_or(0, Vec::len)) as u64
    }
}

/// The production owner.
///
/// Generic over the artifact store because [`ArtifactStore::capture`] is
/// generic and therefore not object-safe. Every write goes through the inbox
/// gateway under the Session writer elected before the chain opened, so no
/// store borrow or lock is ever held by this owner across an `.await`.
#[derive(Debug)]
pub struct DurableAttemptOwner<'a, A: ArtifactStore + Send, S: CommittedFactSink> {
    timing: Option<Arc<dyn grapt_types::timing::TimingObserver>>,
    selection: Option<grapt_store::event::session_message::AssistantSelection>,
    attempt_model: Option<grapt_types::ModelRef>,
    call_projector: Option<tool_input::CallProjector>,
    gateway: InboxGateway,
    writer: FencedWriter,
    artifacts: A,
    clock: ClockCustody<'a>,
    ids: IdCustody<'a>,
    sink: S,
    session: grapt_types::SessionId,
    step: StepNumber,
    /// The Step's lifecycle: what has committed, what streams, and whether
    /// the Step is settled. See [`StepState`].
    state: StepState,
    /// Text and reasoning blocks currently open, keyed by their block ordinal.
    blocks: Vec<(u32, OpenBlock)>,
    /// The most bytes any ONE block has ever held in working memory.
    ///
    /// A high-water mark rather than a current reading, because the reading a
    /// witness can take after the block closes is always zero. This is the
    /// coordinate that proves the accumulator is bounded INDEPENDENTLY of the
    /// item it produced: the captured artifact's length is capped by the
    /// capture boundary whatever the producer did, so length alone cannot
    /// separate a bounded accumulator from an unbounded one that handed the
    /// store too many bytes. This can.
    peak_block_bytes: u64,
    /// Finished reasoning of the current attempt, in close order, not yet
    /// committed because nothing visible followed it.
    held: Vec<HeldReasoning>,
    /// The bytes `held` carries, replay included.
    held_bytes: u64,
    /// Whether the last write's outcome is known. It is unknown while the
    /// write awaits its answer, forever if its caller stopped waiting, and
    /// after an answer that cannot rule out a COMMIT. Past that point the
    /// owner's view of the Step is not known to match the store.
    write: WriteState,
}

/// Where the owner's last write stands. See [`DurableAttemptOwner::write`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteState {
    Known,
    Unknown,
}

/// The Step's lifecycle. Each variant carries exactly the facts legal in
/// it, and every transition REPLACES the whole state instead of patching
/// fields one by one: a Step change cannot leak one Step's message,
/// attempt, or continuation into the next by forgetting a reset, because
/// the old state is gone, not edited.
#[derive(Debug)]
enum StepState {
    /// A fresh Step: no opening committed, nothing adopted. The first
    /// admitted attempt mints the Step's assistant message.
    Fresh,
    /// A RESUMED Step, before it admits the attempt its continuation
    /// authority named. It already owns the message, continues its
    /// ordinals, and no other attempt may be admitted.
    Resumed {
        message: MessageId,
        next_ordinal: ContentOrdinal,
        continuation: PhysicalAttemptId,
    },
    /// One attempt streams. If routing can switch, the assistant opening
    /// waits until the attempt can publish an item or succeeds. `continuation` is the attempt a resume authorized, if this
    /// Step was resumed: every admission must be it.
    Opened {
        message: Option<MessageId>,
        next_ordinal: ContentOrdinal,
        continuation: Option<PhysicalAttemptId>,
        streaming: StreamingAttempt,
    },
    /// The Step wrote its one terminal. `message` is the Step's assistant
    /// message if its opening ever committed; `next_ordinal` records where
    /// the message ended.
    Settled {
        message: Option<MessageId>,
        next_ordinal: ContentOrdinal,
    },
}

impl StepState {
    /// The attempt currently streaming, once admitted.
    fn streaming(&self) -> Option<&StreamingAttempt> {
        match self {
            Self::Opened { streaming, .. } => Some(streaming),
            Self::Fresh | Self::Resumed { .. } | Self::Settled { .. } => None,
        }
    }

    fn streaming_mut(&mut self) -> Option<&mut StreamingAttempt> {
        match self {
            Self::Opened { streaming, .. } => Some(streaming),
            Self::Fresh | Self::Resumed { .. } | Self::Settled { .. } => None,
        }
    }

    /// The attempt a resume authorized, if this Step was resumed.
    fn continuation(&self) -> Option<&PhysicalAttemptId> {
        match self {
            Self::Resumed { continuation, .. } => Some(continuation),
            Self::Opened { continuation, .. } => continuation.as_ref(),
            Self::Fresh | Self::Settled { .. } => None,
        }
    }

    /// The next ordinal this message may claim. A fresh Step starts at the
    /// first; a resumed Step continues where it was cut off.
    fn next_ordinal(&self) -> ContentOrdinal {
        match self {
            Self::Fresh => ContentOrdinal::FIRST,
            Self::Resumed { next_ordinal, .. }
            | Self::Opened { next_ordinal, .. }
            | Self::Settled { next_ordinal, .. } => *next_ordinal,
        }
    }

    /// Record where the message's content ended. A fresh Step's ordinal is
    /// `FIRST` by definition and nothing appends to it.
    fn set_next_ordinal(&mut self, ordinal: ContentOrdinal) {
        match self {
            Self::Resumed { next_ordinal, .. }
            | Self::Opened { next_ordinal, .. }
            | Self::Settled { next_ordinal, .. } => *next_ordinal = ordinal,
            Self::Fresh => {}
        }
    }
}

/// One admitted attempt and what has been seen of it.
#[derive(Debug)]
struct StreamingAttempt {
    id: PhysicalAttemptId,
    /// Whether the attempt produced visible output, by the validator's own
    /// predicate. Past it, a failure stops the Step.
    visible: bool,
    /// Whether the attempt ended in a failure the Step may retry.
    retryable_failure: bool,
}

impl StreamingAttempt {
    fn admitted(id: PhysicalAttemptId) -> Self {
        Self {
            id,
            visible: false,
            retryable_failure: false,
        }
    }
}

enum ClockCustody<'a> {
    Borrowed(&'a (dyn ClockAuthority + Send + Sync)),
    Owned(Arc<dyn ClockAuthority + Send + Sync>),
}

impl std::fmt::Debug for ClockCustody<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("<clock-authority>")
    }
}

impl ClockCustody<'_> {
    fn authority(&self) -> &dyn ClockAuthority {
        match self {
            Self::Borrowed(authority) => *authority,
            Self::Owned(authority) => authority.as_ref(),
        }
    }
}

enum IdCustody<'a> {
    Borrowed(&'a (dyn IdAuthority + Send + Sync)),
    Owned(Arc<dyn IdAuthority + Send + Sync>),
}

impl std::fmt::Debug for IdCustody<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("<id-authority>")
    }
}

impl IdCustody<'_> {
    fn authority(&self) -> &dyn IdAuthority {
        match self {
            Self::Borrowed(authority) => *authority,
            Self::Owned(authority) => authority.as_ref(),
        }
    }
}

impl<'a, A: ArtifactStore + Send, S: CommittedFactSink> DurableAttemptOwner<'a, A, S> {
    /// Elects the Session writer through `gateway`, then constructs the owner
    /// with borrowed authorities.
    ///
    /// Election happens before the first commit because it is an ownership
    /// act: a Step that cannot own its aggregate must fail before a provider
    /// stream opens, not after it has produced output nobody can store. There
    /// is deliberately no zero-argument constructor — a durable owner that
    /// forgot its authorities does not compile.
    #[allow(clippy::too_many_arguments)]
    pub async fn elect(
        gateway: InboxGateway,
        artifacts: A,
        clock: &'a (dyn ClockAuthority + Send + Sync),
        ids: &'a (dyn IdAuthority + Send + Sync),
        sink: S,
        session: grapt_types::SessionId,
        step: StepNumber,
        resume: Option<ResumedMessage>,
    ) -> Result<Self, DurableOwnerError> {
        let writer = SessionWriter::elect(gateway, session).await?;
        Ok(Self::adopt_with(
            writer,
            artifacts,
            ClockCustody::Borrowed(clock),
            IdCustody::Borrowed(ids),
            sink,
            step,
            resume,
        ))
    }

    fn adopt_with(
        writer: SessionWriter,
        artifacts: A,
        clock: ClockCustody<'a>,
        ids: IdCustody<'a>,
        sink: S,
        step: StepNumber,
        resume: Option<ResumedMessage>,
    ) -> Self {
        let (gateway, session, writer) = writer.into_parts();
        Self {
            gateway,
            writer,
            selection: None,
            attempt_model: None,
            call_projector: None,
            timing: None,
            artifacts,
            clock,
            ids,
            sink,
            session,
            step,
            // A resumed Step adopts the message it already owns and continues
            // its ordinals; a fresh one mints on first content and starts at
            // the first ordinal. There is no third combination.
            state: match resume {
                Some(held) => StepState::Resumed {
                    message: held.message().clone(),
                    next_ordinal: held.next_ordinal(),
                    continuation: held.continuation_attempt().clone(),
                },
                None => StepState::Fresh,
            },
            blocks: Vec::new(),
            peak_block_bytes: 0,
            held: Vec::new(),
            held_bytes: 0,
            write: WriteState::Known,
        }
    }

    /// The most bytes one open block has held. See [`Self::peak_block_bytes`]'s
    /// field documentation: this is the working-memory reading, not the
    /// captured length.
    pub fn peak_block_bytes(&self) -> u64 {
        self.peak_block_bytes
    }

    /// The Step's assistant message, if its opening has committed.
    pub fn message(&self) -> Option<&MessageId> {
        match &self.state {
            StepState::Fresh => None,
            StepState::Resumed { message, .. } => Some(message),
            StepState::Opened { message, .. } | StepState::Settled { message, .. } => {
                message.as_ref()
            }
        }
    }

    /// The attempt currently streaming, for facts that name one.
    fn streaming_attempt(&self) -> Option<&PhysicalAttemptId> {
        self.state.streaming().map(|streaming| &streaming.id)
    }

    /// Whether the streaming attempt produced visible output.
    fn attempt_visible(&self) -> bool {
        self.state
            .streaming()
            .is_some_and(|streaming| streaming.visible)
    }

    /// Whether the streaming attempt ended in a failure the Step may retry.
    fn retryable_failure(&self) -> bool {
        self.state
            .streaming()
            .is_some_and(|streaming| streaming.retryable_failure)
    }

    /// Fold one fragment's predicates into the streaming attempt's record.
    fn note_fragment(&mut self, visible: bool, retryable: bool) {
        if let Some(streaming) = self.state.streaming_mut() {
            streaming.visible |= visible;
            streaming.retryable_failure |= retryable;
        }
    }

    /// The streaming attempt counts as visible: a forced commit of held
    /// reasoning publishes it.
    fn mark_visible(&mut self) {
        if let Some(streaming) = self.state.streaming_mut() {
            streaming.visible = true;
        }
    }

    /// Record the Step's one terminal. The message it leaves behind is
    /// whatever the opening committed, if anything did.
    fn mark_settled(&mut self) {
        let message = self.message().cloned();
        let next_ordinal = self.state.next_ordinal();
        self.state = StepState::Settled {
            message,
            next_ordinal,
        };
    }

    /// Install a pre-commit ToolLens name projector so projected wire tool
    /// calls commit canonical identity alongside `session.tool.call.projected.1`.
    pub fn with_call_projector(mut self, projector: tool_input::CallProjector) -> Self {
        self.call_projector = Some(projector);
        self
    }

    pub fn with_timing(mut self, timing: Arc<dyn grapt_types::timing::TimingObserver>) -> Self {
        self.timing = Some(timing);
        self
    }

    pub fn with_selection(
        mut self,
        selection: grapt_store::event::session_message::AssistantSelection,
    ) -> Result<Self, OwnerError> {
        if self.message().is_some() || self.streaming_attempt().is_some() {
            return Err(OwnerError {
                reason: "cannot replace an opened or resumed Step selection".into(),
            });
        }
        self.selection = Some(selection);
        Ok(self)
    }

    /// Whether `failure` ends an attempt the Step answers with another one: a
    /// provider failure that may retry, or a no-progress stall, before any
    /// visible output. Every retryable failure qualifies, including the last
    /// one the bound refuses, so no unfinished block outlives its attempt.
    /// The attempt's own terminal decides: an interrupt that settles an
    /// attempt after its retryable failure arrived is still an interrupt, and
    /// keeps its partial.
    fn retries(&self, failure: &grapt_provider::AttemptFailure) -> bool {
        use grapt_types::{AttemptTerminalReason, ProviderFailureClass};
        !self.attempt_visible()
            && match failure.reason() {
                AttemptTerminalReason::ProviderFailure {
                    class: ProviderFailureClass::NoProgressTimeout,
                } => true,
                AttemptTerminalReason::ProviderFailure { .. } => self.retryable_failure(),
                _ => false,
            }
    }

    /// Whether this Step has already written its one terminal.
    pub fn is_settled(&self) -> bool {
        matches!(self.state, StepState::Settled { .. })
    }

    fn mint<T, F>(&self, what: &'static str, build: F) -> Result<T, OwnerError>
    where
        F: Fn(&str) -> Option<T>,
    {
        build(self.ids.authority().mint().as_str()).ok_or_else(|| OwnerError {
            reason: format!("the identity authority produced an unusable {what} token"),
        })
    }

    fn event_id(&self) -> Result<EventId, OwnerError> {
        self.mint("event", |token| format!("evt_{token}").parse().ok())
    }

    fn now_ms(&self) -> i64 {
        self.clock.authority().now().as_millis()
    }

    /// Refuses every call once a write's outcome is unknown: abandoned before
    /// its answer, or answered without ruling out a COMMIT. Continuing could
    /// repeat a write that did commit, such as a second opening for the same
    /// Step, or build on one that did not.
    fn usable(&self) -> Result<(), OwnerError> {
        if self.write == WriteState::Unknown {
            return Err(OwnerError {
                reason: format!(
                    "step {} has a write whose outcome is unknown; \
                     this owner cannot continue the Step",
                    self.step.value()
                ),
            });
        }
        Ok(())
    }

    /// Commits `work` through the gateway under `durability`: `Full` for the
    /// Step's own facts and tool intents, `Normal` for streaming content,
    /// block openings and usage. This lane has no feed owner, so the
    /// committed notices take their named lossy disposition here.
    async fn commit_write<R, F>(&mut self, durability: Durability, work: F) -> Result<R, OwnerError>
    where
        F: FnOnce(&GovernedTransaction<'_>) -> Result<R, OwnerError> + Send + 'static,
        R: Send + 'static,
    {
        self.usable()?;
        self.write = WriteState::Unknown;
        let answer = match durability {
            Durability::Full => self.gateway.write_full(work).await,
            Durability::Normal => self.gateway.write_normal(work).await,
        };
        let committed = match answer {
            Ok(committed) => committed,
            Err(WriteFailure::Refused(error)) => {
                self.write = WriteState::Known;
                return Err(error);
            }
            Err(WriteFailure::Gateway(error)) => {
                if error.nothing_committed() {
                    self.write = WriteState::Known;
                }
                return Err(OwnerError {
                    reason: error.to_string(),
                });
            }
        };
        self.write = WriteState::Known;
        committed.notices.discard();
        Ok(committed.value)
    }
}

impl<A: ArtifactStore + Send, S: CommittedFactSink> DurableAttemptOwner<'static, A, S> {
    /// Production composition: owned authorities and the Session writer the
    /// drain elected before it opened the chain. Owning the adapters lets a
    /// Location return this owner without a self-borrow escaping `open_chain`.
    pub fn adopt(
        writer: SessionWriter,
        artifacts: A,
        clock: Arc<dyn ClockAuthority + Send + Sync>,
        ids: Arc<dyn IdAuthority + Send + Sync>,
        sink: S,
        step: StepNumber,
        resume: Option<ResumedMessage>,
    ) -> Self {
        Self::adopt_with(
            writer,
            artifacts,
            ClockCustody::Owned(clock),
            IdCustody::Owned(ids),
            sink,
            step,
            resume,
        )
    }

    /// [`Self::elect`] with owned authorities.
    #[allow(clippy::too_many_arguments)]
    pub async fn elect_owned(
        gateway: InboxGateway,
        artifacts: A,
        clock: Arc<dyn ClockAuthority + Send + Sync>,
        ids: Arc<dyn IdAuthority + Send + Sync>,
        sink: S,
        session: grapt_types::SessionId,
        step: StepNumber,
        resume: Option<ResumedMessage>,
    ) -> Result<Self, DurableOwnerError> {
        let writer = SessionWriter::elect(gateway, session).await?;
        Ok(Self::adopt(
            writer, artifacts, clock, ids, sink, step, resume,
        ))
    }
}

fn write(source: WriteError) -> OwnerError {
    OwnerError {
        reason: source.to_string(),
    }
}

#[cfg(test)]
mod tests;
