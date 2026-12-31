//! Write-side Session inbox: durable admission and promotion application services over
//! `grapt_store::EventStore`.
//!
//! Laws:
//! - EVERY admission decision — reconciliation reads included — happens
//!   inside the same immediate transaction as append and projection.
//!   Two contending callers serialize at BEGIN IMMEDIATE and
//!   the loser deterministically observes the winner's row.
//! - `resume: false` is admit-only; the typed `WakeDisposition` is advisory
//!   and nothing here schedules execution.
//! - MessageId exact retry reconciles ONLY when session, text, and delivery
//!   all match. After promotion the durable admitted event AND the projected
//!   user message are BOTH strictly decoded and corroborated; a missing,
//!   duplicate, corrupt, or mismatched record is typed `Corruption`, never a
//!   reconciliation and never a fresh admission.
//! - Promotion selects the next eligible input UNDER the transaction that
//!   promotes it: steers first in admission order, then at most
//!   ONE queued input at the caller-asserted idle boundary. The projector
//!   consumes the pending row only when its session matches the event's
//!   session. Delivery vocabulary is closed. Event ids
//!   come from an infallible mint, so a promotion boundary can never end
//!   part-complete for want of an id.

use crate::inbox::event::{InboxEvent, OperationDeliverySettlement};
use grapt_store::{
    AggregateId, AppendInput, Appended, EventStore, GovernedTransaction, HeldWriters, WriteError,
};
use grapt_types::{
    ArtifactDigest, ArtifactId, ArtifactRef, DeliveryClaimId, DeliveryMode, EventId, EventVersion,
    MessageId, OperationId, RuntimeGeneration, SessionId, SubagentOperationId,
};
use rusqlite::Transaction;
use serde_json::{json, Value};

// JSON can expand an 8 MiB admitted prompt sixfold, plus its envelope.
const MAX_ADMISSION_EVENT_BYTES: i64 = 64 * 1024 * 1024;

mod acceptance;
mod compaction;
mod coordinates;
mod existing;
mod external_notice;
mod history;
pub mod images;
mod native_mail;
mod native_mail_state;
mod operation_delivery;
pub mod options;
pub use options::UserInputOptions;
mod pending;
mod projector;
mod promotion;
mod question_delivery;
mod question_identity;
mod schema;
mod seat_mail;
mod shell_delivery;
mod synthetic;
mod woken_turn;

pub use acceptance::InputAcceptance;
pub use compaction::{
    CompactionAdmission, CompactionAdmitRequest, CompactionFailRequest, CompactionFailure,
    PendingCompaction,
};
pub use existing::PromotedInputKind;
pub use external_notice::ExternalNoticeAdmission;
pub use native_mail_state::{NativeMailResume, SEAT_MAIL_WAKE};
pub use pending::{PendingInput, Withdrawal};
pub use question_delivery::{
    QuestionWake, UnreadAnswers, MAX_LOST_WAKES, QUESTION_RECORD, QUESTION_RESULT,
};
pub use question_identity::{is_question_input, question_record};
pub use seat_mail::SeatMailWake;
pub use shell_delivery::{ShellWake, SHELL_RECORD};
pub use synthetic::SyntheticAdmitRequest;

#[derive(Debug, thiserror::Error)]
pub enum InboxError {
    #[error(transparent)]
    Visibility(#[from] grapt_store::history_visibility::VisibilityError),
    #[error("compacted history: {0}")]
    Compaction(#[from] grapt_store::compaction::CompactionError),
    #[error("promoted history boundary {generation} is not a current committed cut for {session}")]
    HistoryBoundary {
        session: SessionId,
        generation: EventId,
    },
    #[error("session {session} has more than {limit} promoted user messages in the requested history window")]
    PromotedPageTooLong { session: SessionId, limit: usize },
    #[error("admission coordinate page exceeds {limit} inputs")]
    CoordinatePageTooLong { limit: usize },
    #[error("pending input catalog violates its bound: {0}")]
    PendingBound(&'static str),
    #[error("native inbox wake is held; explicit human resume is required")]
    NativeWakeHeld,
    #[error(transparent)]
    Store(#[from] WriteError),
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("input {input} exists with a different {differs} (exact retry must match session, text, and delivery)")]
    Conflict {
        input: MessageId,
        differs: &'static str,
    },
    #[error("input id {input} is reserved for the service's own records; use another id")]
    ReservedInput { input: MessageId },
    #[error("input {input}: durable record corrupt: {reason}")]
    Corruption { input: MessageId, reason: String },
    #[error("input {input} was stopped before it was admitted; send it again with a new id")]
    WithdrawnBeforeAdmission { input: MessageId },
    #[error("compaction {input} already ran; request a new one with a new id")]
    CompactionSettled { input: MessageId },
    #[error("pending row id {raw:?} corrupt: {reason}")]
    CorruptPendingId { raw: String, reason: String },
    #[error("event version 1 must exist")]
    Version,
    #[error(
        "operation delivery capacity exhausted for {session}: pending {pending}/{max_pending}, bytes {bytes}/{max_bytes}"
    )]
    DeliveryCapacity {
        session: SessionId,
        pending: u64,
        max_pending: u64,
        bytes: u64,
        max_bytes: u64,
    },
    #[error("no stored operation-delivery authority for subagent {subagent} claim {claim}")]
    MissingOperationDeliveryAuthority {
        subagent: SubagentOperationId,
        claim: DeliveryClaimId,
    },
    #[error("stored operation-delivery authority for subagent {subagent} is corrupt: {reason}")]
    CorruptOperationDeliveryAuthority {
        subagent: SubagentOperationId,
        reason: String,
    },
}

/// Advisory wake disposition. Scheduling is owned by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeDisposition {
    /// `resume: false` — durable admission only.
    AdmitOnly,
    /// `resume: true` — the caller may advise its supervisor to wake.
    WakeAdvised,
    /// Existing admission is already retired/terminal; no wake is advised.
    Settled,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AdmitOutcome {
    /// New durable admission at this event sequence.
    Admitted { seq: u64, wake: WakeDisposition },
    /// Exact retry of an existing admission (pending or already promoted).
    Reconciled { wake: WakeDisposition },
}

/// Presentation provenance is part of exact-retry identity, never authority.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UserInputOrigin {
    #[default]
    Human,
    SeatStartup,
}

#[derive(Debug)]
pub struct AdmitRequest<'a> {
    pub event_id: &'a EventId,
    pub session: &'a SessionId,
    pub input: &'a MessageId,
    pub text: &'a str,
    pub delivery: DeliveryMode,
    pub resume: bool,
    pub created_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromoteScope {
    /// Promote pending steers and native work explicitly resumed by a human
    /// into the turn that is running.
    Steer,
    /// The same where no turn runs, so what is promoted opens one under its own
    /// limits. The record of an answered question sets none and stays pending:
    /// it joins the turn another input opens, and is never lost before that
    /// turn starts.
    SteerAtIdle,
    /// The steers of [`Self::SteerAtIdle`] first; then, because the caller
    /// asserts the Session is otherwise idle, exactly ONE ordinary queued input.
    InputAtIdle,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Promoted {
    pub input: MessageId,
    pub delivery: DeliveryMode,
    pub seq: u64,
}

/// Outcome of attempting to promote the next eligible pending input.
#[derive(Debug, PartialEq, Eq)]
pub enum PromoteOutcome {
    /// One eligible pending input was durably promoted.
    Promoted(Promoted),
    /// No input was promoted, but one or more stale synthetic resume inputs
    /// were retired out of `session_pending` so live listeners must refresh.
    RetiredOnly { retired: usize },
    /// No eligible input existed and `session_pending` was unchanged.
    Empty,
}

fn delivery_str(d: DeliveryMode) -> &'static str {
    match d {
        DeliveryMode::Steer => "steer",
        DeliveryMode::Queue => "queue",
    }
}

fn delivery_from_str(raw: &str) -> Option<DeliveryMode> {
    match raw {
        "steer" => Some(DeliveryMode::Steer),
        "queue" => Some(DeliveryMode::Queue),
        _ => None,
    }
}

/// Projects an admitted event into `session_pending` and a promoted event
/// into pending-consumption + the visible `session_message` row — always
/// inside the append transaction (the bus.ts projector law). Public so a
/// Session fork projects the inputs it copies exactly as they were first
/// projected.
#[derive(Debug, Default)]
pub struct InboxProjector;

/// The durable Session inbox. Every mutation, including its decision reads,
/// is one immediate transaction on the store it runs on: by default a store
/// it owns ([`OwnedStore`]), or `&mut EventStore` lent by the store gateway's
/// writer thread through `InboxGateway`.
#[derive(Debug)]
pub struct Inbox<S = OwnedStore> {
    store: S,
}

/// A store an [`Inbox`] can run on.
pub trait InboxStore: std::ops::DerefMut<Target = EventStore> {}

impl<T: std::ops::DerefMut<Target = EventStore>> InboxStore for T {}

/// The store an [`Inbox`] owns: the writer store, or a pooled read lease.
#[derive(Debug)]
pub struct OwnedStore(StoreHandle);

#[derive(Debug)]
enum StoreHandle {
    Writer(EventStore),
    Reader(grapt_store::read_pool::ReadLease),
}

impl std::ops::Deref for OwnedStore {
    type Target = EventStore;
    fn deref(&self) -> &EventStore {
        match &self.0 {
            StoreHandle::Writer(store) => store,
            StoreHandle::Reader(read) => read.store(),
        }
    }
}

impl std::ops::DerefMut for OwnedStore {
    fn deref_mut(&mut self) -> &mut EventStore {
        match &mut self.0 {
            StoreHandle::Writer(store) => store,
            StoreHandle::Reader(read) => read.store_mut(),
        }
    }
}

/// A store an [`Inbox`] hands out through [`Inbox::store`] and
/// [`Inbox::store_mut`]. [`ReadOnlyStore`] is not one.
pub trait ExposedStore: InboxStore {}

impl ExposedStore for OwnedStore {}

impl ExposedStore for &mut EventStore {}

/// The store a gateway read runs on. It exposes neither the store nor its
/// connection, and a shared `Inbox` reaches only reads, so a read cannot
/// write even when a memory store serves it on the writer connection.
#[derive(Debug)]
pub struct ReadOnlyStore<'s>(&'s mut EventStore);

impl std::ops::Deref for ReadOnlyStore<'_> {
    type Target = EventStore;
    fn deref(&self) -> &EventStore {
        self.0
    }
}

impl std::ops::DerefMut for ReadOnlyStore<'_> {
    fn deref_mut(&mut self) -> &mut EventStore {
        self.0
    }
}

impl<'s> Inbox<&'s mut EventStore> {
    /// Run on a lent store whose inbox tables are already ensured.
    pub(in crate::inbox) fn lent(store: &'s mut EventStore) -> Self {
        Self { store }
    }
}

impl<'s> Inbox<ReadOnlyStore<'s>> {
    /// Read a lent store whose inbox tables are already ensured.
    pub(in crate::inbox) fn read_only(store: &'s mut EventStore) -> Self {
        Self {
            store: ReadOnlyStore(store),
        }
    }
}

/// Exact durable coordinates of one admitted input, exposed as a typed Inbox
/// projection so product code never reaches into the event table or decodes
/// provider-shaped JSON on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionCoordinates {
    pub seq: u64,
    pub created_ms: i64,
}

/// One promoted input as the Inbox projector committed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromotedInput {
    pub text: String,
    pub seq: u64,
    pub metadata: Option<Value>,
}

/// One projected user message with the identity and durable order needed to
/// rebuild a public transcript after a process restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromotedMessage {
    pub input: MessageId,
    pub kind: PromotedInputKind,
    pub text: String,
    pub description: Option<String>,
    pub metadata: Option<Value>,
    pub seq: u64,
}

impl Inbox {
    pub fn new(store: EventStore) -> Result<Self, InboxError> {
        Self::ensure_tables(store.connection())?;
        Ok(Self {
            store: OwnedStore(StoreHandle::Writer(store)),
        })
    }

    /// Borrow an already initialized database without DDL or writer authority.
    pub fn from_read(read: grapt_store::read_pool::ReadLease) -> Self {
        Self {
            store: OwnedStore(StoreHandle::Reader(read)),
        }
    }

    /// End a finite read projection and return its idle connection to the pool.
    pub fn finish_read(self) -> Result<(), grapt_store::read_pool::ReadPoolError> {
        match self.store.0 {
            StoreHandle::Reader(read) => read.finish(),
            StoreHandle::Writer(_) => Ok(()),
        }
    }

    /// End a finite read projection whose connection must not be reused.
    ///
    /// A read that failed mid-projection may have left its reader unable to
    /// reach the database it just failed on, so this closes it and returns only
    /// the capacity. See [`ReadLease::discard`](grapt_store::read_pool::ReadLease::discard).
    pub fn discard_read(self) {
        match self.store.0 {
            StoreHandle::Reader(read) => read.discard(),
            StoreHandle::Writer(_) => {}
        }
    }
}

impl<S: ExposedStore> Inbox<S> {
    pub fn store(&self) -> &EventStore {
        &self.store
    }

    /// Mutable store access for the OTHER durable writers that share this
    /// Session's aggregate — the execution owner's Step facts, for instance.
    ///
    /// Admission and promotion stay on the writer connection. A pooled inbox
    /// has a database-enforced read-only connection and cannot commit.
    pub fn store_mut(&mut self) -> &mut EventStore {
        &mut self.store
    }
}

impl<S: InboxStore> Inbox<S> {
    /// Durable admission: reconciliation reads, the decision, and the
    /// append+projection all inside ONE immediate transaction.
    pub fn admit(&mut self, request: AdmitRequest<'_>) -> Result<AdmitOutcome, InboxError> {
        self.admit_with_images(request, &[])
    }

    /// Capture pixels first; append these exact immutable references atomically with admission.
    pub fn admit_with_images(
        &mut self,
        request: AdmitRequest<'_>,
        images: &[grapt_types::ArtifactRef],
    ) -> Result<AdmitOutcome, InboxError> {
        self.admit_with_origin(request, images, UserInputOrigin::Human)
    }

    /// The existing user admission transaction also owns startup provenance.
    pub fn admit_with_origin(
        &mut self,
        request: AdmitRequest<'_>,
        images: &[grapt_types::ArtifactRef],
        origin: UserInputOrigin,
    ) -> Result<AdmitOutcome, InboxError> {
        self.admit_with_options(
            request,
            UserInputOptions {
                images,
                origin,
                max_steps: None,
                max_budget_usd: None,
                background_timeout: None,
            },
        )
    }

    /// Execution bounds and images are part of the exact admission identity.
    pub fn admit_with_options(
        &mut self,
        request: AdmitRequest<'_>,
        options: UserInputOptions<'_>,
    ) -> Result<AdmitOutcome, InboxError> {
        question_identity::refuse_background(request.input)?;
        let metadata = options.metadata()?;
        let wake = if request.resume {
            WakeDisposition::WakeAdvised
        } else {
            WakeDisposition::AdmitOnly
        };
        let held = self.store.held_writers();
        let aggregate = AggregateId::Session(request.session.clone());
        let tx = self.store.governed_transaction()?;

        if let Some(existing) = Inbox::find_existing(&tx, request.session, request.input)? {
            let outcome = Inbox::reconcile_user(&request, existing, wake, metadata.as_ref());
            tx.commit()?.discard();
            return outcome;
        }
        // Its sender stopped this id before its admission arrived: a late
        // admission never runs.
        if existing::was_withdrawn(&tx, request.session.as_str(), request.input)? {
            return Err(InboxError::WithdrawnBeforeAdmission {
                input: request.input.clone(),
            });
        }

        pending::check_admission_capacity(&tx, request.session, request.input, request.text)?;
        let mut data = json!({
            "sessionID": request.session.as_str(),
            "inputID": request.input.as_str(),
            "input": {
                "type": "user",
                "data": { "text": request.text },
                "delivery": delivery_str(request.delivery),
            },
        });
        if let Some(metadata) = metadata {
            data["input"]["data"]["metadata"] = metadata;
        }
        let version = EventVersion::new(1).ok_or(InboxError::Version)?;
        let appended = EventStore::append_within(
            &tx,
            AppendInput {
                id: request.event_id,
                aggregate: aggregate.clone(),
                writer: held.token(&aggregate)?,
                kind_name: "session.input.admitted",
                version,
                created_ms: request.created_ms,
                data: &data,
            },
            &mut [&mut InboxProjector],
        )
        .map_err(pending::admission_write_error)?;
        tx.commit()?.discard();
        let seq = match appended {
            Appended::Committed { seq } | Appended::Idempotent { seq } => seq,
        };
        Ok(AdmitOutcome::Admitted { seq, wake })
    }
}
