//! The production [`AttemptSource`]: the runtime consumer of the provider's
//! public [`AttemptOpener`].
//!
//! Release `IA0-U2-AUTHORING-R1`: "Runtime consumes it as the production
//! AttemptSource, reserves the existing attempt receipt before open, holds exact
//! custody through every clean/error/cancel durable terminal, settles before
//! release, and publishes only after commit."
//!
//! [`ProviderAttemptSource::prepare`] is synchronous and runs, in order:
//! handoff check, plan, mint, open, reserve + permit, custody into the ledger.
//! Each step carries its own reason at its own arm below; why the ORDER is that
//! order is recorded in this module's introducing commit.
//!
//! It opens no socket, writes no Step terminal (settlement owns both), and
//! never notifies before a commit (the owner seam refuses that order).

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, MutexGuard};

use grapt_provider::{
    AdapterState, AttemptCustody, AttemptFragment, AttemptOpener, AttemptReader,
    ProviderFailureClass,
};
use grapt_session::inbox::InboxGateway;
use grapt_store::{
    AttemptRecordCeiling, EventStore, FencedWriter, GovernedTransaction, TerminalCoordinates,
    WriteError,
};
use grapt_types::{
    AttemptOrdinal, BoundedAttemptId, BoundedSessionId, DurableAttemptReceipt, IdAuthority,
    PhysicalAttemptId, ReservedMarker, SessionId, SettledMarker, StepNumber, Timestamp,
};

use crate::application::Clock;
use crate::attempt_admission::{
    AttemptAdmissionRefusal, AttemptPreparation, ReservedAttemptAdmission, UnopenedAttempt,
};
use crate::attempt_planning::capacity;
use crate::step::{AttemptSource, HistoryGeneration, StepTerminalHandoff};
use crate::supervisor::ProviderReader;

mod compaction;
mod pending_plan;
mod request_cache;
mod reservation;
pub use crate::attempt_planning::{
    AttemptPlan, ContextAdmissionRefusal, ContextPreparationFailure, PlanRefusal, PlanRefusalCause,
    PlannedAttempt,
};
use compaction::CompactionBinding;
pub use compaction::{ProviderCompactionCall, SummaryRefusal, MAX_SUMMARY_CALLS};

/// One reserved attempt's custody, held from reserve until its receipt settles.
struct CustodyEntry {
    attempt: PhysicalAttemptId,
    custody: AttemptCustody,
}

/// The custody ledger the source fills at reserve and the settlement owner
/// drains at the Step-terminal commit, pairing "receipt reserved" with "custody
/// held": an entry exists exactly while a durable receipt awaits its terminal,
/// and its custody is released only after the settling commit.
#[derive(Clone)]
pub struct AttemptCustodyLedger {
    entries: Arc<Mutex<Vec<CustodyEntry>>>,
}

impl core::fmt::Debug for AttemptCustodyLedger {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let held = match self.entries.lock() {
            Ok(entries) => entries.len(),
            Err(poisoned) => poisoned.into_inner().len(),
        };
        f.debug_struct("AttemptCustodyLedger")
            .field("held", &held)
            .finish()
    }
}

impl AttemptCustodyLedger {
    fn new() -> Self {
        Self {
            entries: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<CustodyEntry>> {
        match self.entries.lock() {
            Ok(entries) => entries,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn hold(&self, attempt: PhysicalAttemptId, custody: AttemptCustody) {
        self.lock().push(CustodyEntry { attempt, custody });
    }

    /// Drop the custody of an attempt whose admission committed nothing.
    fn forget(&self, attempt: &PhysicalAttemptId) {
        self.lock().retain(|entry| &entry.attempt != attempt);
    }

    /// How many custodies are currently held. Witness surface.
    pub fn held(&self) -> usize {
        self.lock().len()
    }
}

/// The settlement owner's half of the ledger: settle every held receipt inside
/// the Step-terminal transaction, then release custody after that commit.
#[derive(Debug, Clone)]
pub struct ProviderReceiptSettlement {
    ledger: AttemptCustodyLedger,
    ceiling: AttemptRecordCeiling,
}

impl ProviderReceiptSettlement {
    /// Settle every held attempt's durable receipt INSIDE `tx`, the transaction
    /// carrying the Step terminal append. Returns the attempts settled, which
    /// the caller reports to [`Self::release`] only after the commit. Custody
    /// stays in the ledger across this call on purpose: if the commit fails the
    /// receipts are unsettled and the custody is still held, which is true.
    pub(crate) fn settle_within(
        &self,
        tx: &GovernedTransaction<'_>,
        writer: grapt_store::FencedWriter,
        settled_at_ms: i64,
    ) -> Result<Vec<PhysicalAttemptId>, WriteError> {
        let _settle = tx.timing_span(grapt_types::timing::TimingStage::ReceiptSettle);
        let entries = self.ledger.lock();
        let mut settled = Vec::with_capacity(entries.len());
        for entry in entries.iter() {
            // Custody must cover the attempt whose receipt is settled: the
            // pairing made at reserve is re-asserted here, so a ledger holding
            // a foreign custody refuses rather than settling against it.
            debug_assert_eq!(entry.custody.attempt(), &entry.attempt);
            EventStore::settle_attempt_ordinary_terminal_within(
                tx,
                &entry.attempt,
                writer,
                self.ceiling,
                SettledMarker::new(Timestamp::from_millis(settled_at_ms)),
            )?;
            settled.push(entry.attempt.clone());
        }
        Ok(settled)
    }

    /// Drop the custody of every settled attempt. Called only after the
    /// settling transaction committed — this is "settles before release".
    pub(crate) fn release(&self, settled: &[PhysicalAttemptId]) {
        let mut entries = self.ledger.lock();
        entries.retain(|entry| !settled.contains(&entry.attempt));
    }
}

/// Product-owned observer of one volatile 4xx detail, before its failure is forwarded.
/// The reader awaits it without holding any store or Session lock.
pub trait ProviderErrorObserver: Send + Sync {
    fn observe(
        &self,
        attempt: PhysicalAttemptId,
        detail: grapt_provider::ProviderErrorDetail,
    ) -> crate::BoxFuture<'static, ()>;
}

mod fallback;
pub use fallback::MissingFallbackOpener;

/// The production attempt source. See the module note for the prepare order.
#[allow(
    missing_debug_implementations,
    reason = "it owns an AttemptOpener, which owns credential material"
)]
pub struct ProviderAttemptSource<P: AttemptPlan> {
    opener: Arc<AttemptOpener>,
    fallbacks: Option<fallback::Routing>,
    error_observer: Option<Arc<dyn ProviderErrorObserver>>,
    capacity_observer: Option<Arc<dyn Fn(Option<usize>) + Send + Sync>>,
    capacity_error: Option<AttemptAdmissionRefusal>,
    capacity_progress: tokio::sync::watch::Sender<()>,
    child_capacity: Option<std::num::NonZeroUsize>,
    gateway: InboxGateway,
    ids: Arc<dyn IdAuthority + Send + Sync>,
    clock: Arc<dyn Clock>,
    session: SessionId,
    ceiling: AttemptRecordCeiling,
    planner: P,
    plan_state: pending_plan::PlanState,
    ledger: AttemptCustodyLedger,
    terminal: Option<StepTerminalHandoff>,
    compaction: Arc<Mutex<CompactionBinding>>,
    /// The place [`AttemptSource::reserve_capacity`] holds for the next attempt.
    capacity: grapt_provider::AttemptCapacity,
    /// An admission whose answer never arrived: its caller stopped waiting,
    /// or the answer could not rule out a commit. It is reconciled before
    /// another attempt is minted.
    unanswered: Option<PhysicalAttemptId>,
}

impl<P: AttemptPlan> ProviderAttemptSource<P> {
    pub fn new(
        opener: Arc<AttemptOpener>,
        gateway: InboxGateway,
        ids: Arc<dyn IdAuthority + Send + Sync>,
        clock: Arc<dyn Clock>,
        session: SessionId,
        ceiling: AttemptRecordCeiling,
        mut planner: P,
    ) -> Self {
        planner.set_service_tier(opener.service_tier());
        Self {
            opener,
            fallbacks: None,
            error_observer: None,
            capacity_observer: None,
            capacity_error: None,
            child_capacity: None,
            capacity_progress: tokio::sync::watch::channel(()).0,
            gateway,
            ids,
            clock,
            session,
            ceiling,
            planner,
            plan_state: pending_plan::PlanState::default(),
            ledger: AttemptCustodyLedger::new(),
            terminal: None,
            compaction: Arc::new(Mutex::new(CompactionBinding::default())),
            capacity: grapt_provider::AttemptCapacity::default(),
            unanswered: None,
        }
    }

    /// Retain the ordered routes and their independently bound opener leases
    /// from the same provider publication as the initial target.
    pub fn with_fallback_chain(
        mut self,
        chain: &grapt_provider::fallback::FallbackChain,
        openers: &std::collections::BTreeMap<grapt_types::ProviderId, Arc<AttemptOpener>>,
    ) -> Result<Self, MissingFallbackOpener> {
        self.fallbacks = fallback::Routing::bind(chain, openers)?;
        Ok(self)
    }

    /// Install the product observer on this source's exact physical attempts.
    pub fn with_error_observer(mut self, observer: Arc<dyn ProviderErrorObserver>) -> Self {
        self.error_observer = Some(observer);
        self
    }

    /// Observe actual capacity waits, including their cancellation, without
    /// changing admission policy or minting an attempt.
    pub fn with_capacity_observer(
        mut self,
        observer: Arc<dyn Fn(Option<usize>) + Send + Sync>,
    ) -> Self {
        self.capacity_observer = Some(observer);
        self
    }

    /// Use the shared child pool; the root pool remains independent.
    pub fn with_child_capacity(mut self, capacity: std::num::NonZeroUsize) -> Self {
        self.child_capacity = Some(capacity);
        self
    }

    /// A summary-call port sharing this source's admission and receipt custody.
    /// Every port of this source shares one binding: one summary call, and one
    /// fallback after it ended uncommitted, per compaction. It cannot mint a
    /// terminal.
    pub fn compaction_call(&self) -> ProviderCompactionCall {
        ProviderCompactionCall {
            opener: self.opener.clone(),
            error_observer: self.error_observer.clone(),
            capacity_observer: self.capacity_observer.clone(),
            child_capacity: self.child_capacity,
            gateway: self.gateway.clone(),
            ids: self.ids.clone(),
            clock: self.clock.clone(),
            session: self.session.clone(),
            ceiling: self.ceiling,
            ledger: self.ledger.clone(),
            binding: self.compaction.clone(),
        }
    }

    /// Plan, mint, open and durably admit one attempt. Custody is held
    /// before the admission is written, so an answer that never arrives, or
    /// cannot rule out a COMMIT, leaves the receipt for the Step terminal to
    /// settle rather than unowned.
    pub(crate) async fn admit(
        &mut self,
        step: StepNumber,
        ordinal: u32,
        generation: HistoryGeneration,
    ) -> AttemptPreparation<ProviderStreamReader> {
        // Taken first, so a preparation refused before its open frees the
        // place at once: a compaction it asks for must not wait on it.
        let capacity = std::mem::take(&mut self.capacity);
        if let Some(refusal) = self.capacity_error.take() {
            return AttemptPreparation::refused(refusal);
        }
        if let Err(refusal) = self.reconcile_unanswered().await {
            return AttemptPreparation::refused(refusal);
        }
        // 1. The terminal handoff must exist and name THIS Step.
        let (terminal, writer) = match self.terminal_for(step) {
            Ok(coordinates) => coordinates,
            Err(refusal) => return AttemptPreparation::refused(refusal),
        };

        // 2. Plan once, retaining the request across transient admission waits.
        let planned = match self.plan_state.prepare(
            &mut self.planner,
            step,
            ordinal,
            generation,
            &self.compaction,
        ) {
            Ok(planned) => planned,
            Err(refusal) => return AttemptPreparation::refused(refusal),
        };

        let spend = match self.admit_spend(&planned) {
            Ok(spend) => spend,
            Err(refusal) => return AttemptPreparation::refused(refusal),
        };

        // 3. Mint the attempt identity from the injected authority.
        let token = self.ids.mint();
        let Some(attempt) = PhysicalAttemptId::new(token.as_str()) else {
            return AttemptPreparation::refused(AttemptAdmissionRefusal::PlanRefused {
                detail: "the id authority returned an empty token".to_owned(),
            });
        };

        // 4. The sealed binding and staging. Zero bytes; a refusal here wrote
        //    nothing durable, which is why open precedes reserve — a refused
        //    open must not leave a receipt for an attempt that never existed.
        if let Some(refusal) = open_refusal_faulted() {
            return AttemptPreparation::refused(refusal);
        }
        let fallback_status = self
            .fallbacks
            .as_mut()
            .map(|routes| routes.begin(planned.request.model()));
        let model = fallback_status
            .as_ref()
            .map(|_| planned.authority.model().model_ref().clone());
        let opened = match self.opener.open_reserved_for_session(
            attempt.clone(),
            planned.authority,
            planned.request,
            capacity,
            Some(&self.session),
        ) {
            Ok(opened) => opened.with_diagnostic_session(&self.session),
            Err(refusal) => return AttemptPreparation::refused(open_admission_refusal(refusal)),
        };

        // 5. Reserve the durable receipt and send permit BEFORE the stream can
        //    open. A store refusal discards the staged reader unpolled.
        let Some(receipt_ordinal) = ordinal.checked_add(compaction::lock(&self.compaction).calls)
        else {
            return AttemptPreparation::refused(AttemptAdmissionRefusal::StoreRefused {
                detail: "physical receipt ordinal overflowed".to_owned(),
            });
        };
        let reservation = match self.reservation(
            &attempt,
            step,
            receipt_ordinal,
            (terminal, writer),
            (planned.context.as_ref(), planned.operation_mail.as_ref()),
            opened.cache_fingerprint(),
        ) {
            Ok(reservation) => reservation,
            Err(error) => {
                return AttemptPreparation::refused(AttemptAdmissionRefusal::StoreFailure(
                    crate::SharedError::erased(error),
                ))
            }
        };
        // 6. Custody is held from this moment until the settlement owner
        //    settles the receipt and the settling transaction commits.
        let (custody, reader) = opened.into_parts();
        if let Err(refusal) = self.commit_admission(&attempt, custody, reservation).await {
            return AttemptPreparation::refused(refusal);
        }
        self.planner.admitted(&attempt);
        {
            let mut binding = compaction::lock(&self.compaction);
            binding.generation = Some(generation);
            binding.preceding_ordinal = Some(ordinal);
        }

        let observer = self.error_observer.clone();
        let observed_attempt = attempt.clone();
        let unopened = UnopenedAttempt::new(attempt.clone(), move || {
            let mut reader = ProviderStreamReader::new(reader);
            reader.fallback_status = fallback_status;
            reader.spend = spend;
            reader.error_observer = observer.map(|observer| (observer, observed_attempt));
            reader
        });
        AttemptPreparation::reserved(unopened, ReservedAttemptAdmission::new(attempt, model))
    }

    fn admit_spend(
        &self,
        planned: &PlannedAttempt,
    ) -> Result<Option<crate::spend_budget::ProviderCallSpend>, AttemptAdmissionRefusal> {
        self.terminal
            .as_ref()
            .and_then(StepTerminalHandoff::spend_budget)
            .map(|b| {
                b.attempt(
                    planned.authority.model(),
                    planned.request.family(),
                    &self.opener,
                )
            })
            .transpose()
            .map_err(|error| AttemptAdmissionRefusal::PlanRefused {
                detail: error.to_string(),
            })
    }

    /// The terminal coordinates of `step`'s handoff, refused when the handoff
    /// is absent or names another Step.
    fn terminal_for(
        &self,
        step: StepNumber,
    ) -> Result<(TerminalCoordinates, FencedWriter), AttemptAdmissionRefusal> {
        match &self.terminal {
            Some(handoff) if handoff.step() == step => Ok((
                TerminalCoordinates::new(handoff.event().clone(), handoff.created_ms()),
                handoff.writer(),
            )),
            Some(handoff) => Err(AttemptAdmissionRefusal::MissingStepTerminal {
                detail: format!(
                    "the handoff names step {} but step {} is preparing",
                    handoff.step().value(),
                    step.value()
                ),
            }),
            None => Err(AttemptAdmissionRefusal::MissingStepTerminal {
                detail: "no terminal handoff was received".to_owned(),
            }),
        }
    }

    /// Hold `custody`, then commit `reservation`. Only an answer that rules
    /// out a commit releases the custody; an unknown one keeps it for the
    /// Step terminal.
    async fn commit_admission(
        &mut self,
        attempt: &PhysicalAttemptId,
        custody: AttemptCustody,
        reservation: reservation::Reservation,
    ) -> Result<(), AttemptAdmissionRefusal> {
        self.ledger.hold(attempt.clone(), custody);
        self.unanswered = Some(attempt.clone());
        let answer = reservation::reserve(&self.gateway, reservation).await;
        match answer {
            Ok(()) => {
                self.unanswered = None;
                Ok(())
            }
            Err(error) => {
                if error.nothing_committed() {
                    self.unanswered = None;
                    self.ledger.forget(attempt);
                }
                Err(AttemptAdmissionRefusal::StoreFailure(
                    crate::SharedError::erased(error),
                ))
            }
        }
    }

    /// Learn whether an unanswered admission committed before minting another.
    /// The check queues behind that write on the writer, so its answer is
    /// final. A committed receipt refuses this preparation: at most one
    /// permitted receipt stands per attempt slot, and the Step terminal
    /// settles the held custody. An absent one releases the custody.
    async fn reconcile_unanswered(&mut self) -> Result<(), AttemptAdmissionRefusal> {
        let Some(attempt) = self.unanswered.clone() else {
            return Ok(());
        };
        let (probe, ceiling) = (attempt.clone(), self.ceiling);
        let committed = self
            .gateway
            .exclusive(move |inbox| inbox.store().attempt_receipt(&probe, ceiling))
            .await;
        match committed {
            Ok(Ok(None)) => {
                self.ledger.forget(&attempt);
                self.unanswered = None;
                Ok(())
            }
            Ok(Ok(Some(_))) => Err(AttemptAdmissionRefusal::StoreRefused {
                detail: format!(
                    "attempt {} was admitted after its caller stopped waiting; \
                     the Step terminal settles it",
                    attempt.as_str()
                ),
            }),
            Ok(Err(error)) => Err(AttemptAdmissionRefusal::StoreRefused {
                detail: format!("an earlier admission's outcome is unreadable: {error}"),
            }),
            Err(error) => Err(AttemptAdmissionRefusal::StoreRefused {
                detail: format!("an earlier admission's outcome is unreadable: {error}"),
            }),
        }
    }

    /// The ledger, for witnesses that assert custody is held and released at
    /// the right moments.
    pub fn ledger(&self) -> &AttemptCustodyLedger {
        &self.ledger
    }

    /// The owned admission the gateway commits, or why it cannot be built.
    fn reservation(
        &self,
        attempt: &PhysicalAttemptId,
        step: StepNumber,
        ordinal: u32,
        (terminal, writer): (TerminalCoordinates, FencedWriter),
        (context, operation_mail): (
            Option<&grapt_types::RequestContextIdentity>,
            Option<&grapt_session::inbox::operation_mail::OperationMailBatch>,
        ),
        fingerprint: Option<grapt_types::request_cache::RequestCacheFingerprint>,
    ) -> Result<reservation::Reservation, ReservationBoundsError> {
        let Some(maximum) = NonZeroU32::new(self.ceiling.get()) else {
            return Err(ReservationBoundsError::ZeroCeiling);
        };
        let Some(ordinal) = AttemptOrdinal::new(ordinal) else {
            return Err(ReservationBoundsError::ZeroOrdinal);
        };
        let bounded_attempt = BoundedAttemptId::new(attempt.clone(), maximum)
            .map_err(ReservationBoundsError::Attempt)?;
        let bounded_session = BoundedSessionId::new(self.session.clone(), maximum)
            .map_err(ReservationBoundsError::Session)?;
        let reserved = ReservedMarker::new(Timestamp::from_millis(self.clock.now_ms()));
        Ok(reservation::Reservation {
            session: self.session.clone(),
            attempt: attempt.clone(),
            step,
            receipt: DurableAttemptReceipt::reserved(
                bounded_attempt,
                bounded_session,
                step,
                ordinal,
                reserved,
            ),
            terminal,
            writer,
            ceiling: self.ceiling,
            context: context.cloned(),
            fingerprint,
            operation_mail: operation_mail.cloned(),
            ids: Arc::clone(&self.ids),
            clock: Arc::clone(&self.clock),
        })
    }
}

#[derive(Debug, thiserror::Error)]
enum ReservationBoundsError {
    #[error("the attempt record ceiling is zero")]
    ZeroCeiling,
    #[error("attempt ordinals are 1-based")]
    ZeroOrdinal,
    #[error("attempt identity refuses the ceiling: {0:?}")]
    Attempt(grapt_types::IdTooLong),
    #[error("session identity refuses the ceiling: {0:?}")]
    Session(grapt_types::IdTooLong),
}

/// A saturated provider is a wait; any other open refusal fails the attempt.
fn open_admission_refusal(refusal: grapt_provider::AttemptOpenRefusal) -> AttemptAdmissionRefusal {
    if refusal.is_saturated() {
        AttemptAdmissionRefusal::Saturated {
            detail: refusal.to_string(),
        }
    } else {
        AttemptAdmissionRefusal::OpenFailure(refusal.into())
    }
}

/// Fault injection for the admission-refusal witness: the open step refuses
/// before any byte is staged or sent. Testkit builds only.
#[cfg(feature = "loopback-testkit")]
fn open_refusal_faulted() -> Option<AttemptAdmissionRefusal> {
    std::env::var_os("GRAPT_TESTKIT_OPEN_REFUSAL").map(|_| AttemptAdmissionRefusal::OpenRefused {
        detail: "testkit open refusal".to_owned(),
    })
}

#[cfg(not(feature = "loopback-testkit"))]
fn open_refusal_faulted() -> Option<AttemptAdmissionRefusal> {
    None
}

impl<P: AttemptPlan> AttemptSource for ProviderAttemptSource<P> {
    type Reader = ProviderStreamReader;

    fn fallback_remaining(&self) -> u32 {
        self.fallbacks
            .as_ref()
            .map_or(0, fallback::Routing::remaining)
    }

    fn provider_fallback(
        &mut self,
        policy: grapt_provider::fallback::FallbackPolicy,
    ) -> Option<grapt_provider::fallback::FallbackTrace> {
        let (trace, opener) = self
            .fallbacks
            .as_mut()?
            .advance(&mut self.planner, policy)?;
        self.planner.set_service_tier(opener.service_tier());
        self.opener = Arc::clone(&opener);
        compaction::lock(&self.compaction).alternate = Some((trace.to.clone(), opener));
        self.plan_state.clear();
        Some(trace)
    }

    fn retrying(&mut self, notice: Option<crate::step::RetryNotice>) {
        self.planner.retrying(notice);
    }

    fn jitter_coordinate(&self) -> Option<&str> {
        Some(self.session.as_str())
    }

    fn promote_input(
        &mut self,
        input: &grapt_types::MessageId,
    ) -> Result<(), crate::step::InputContextError> {
        self.plan_state.clear();
        self.planner.promote_input(input)
    }

    fn output_continuation(&mut self, enabled: bool) -> bool {
        self.planner.output_continuation(enabled)
    }

    fn capacity_progress(&self) -> Option<tokio::sync::watch::Receiver<()>> {
        Some(self.capacity_progress.subscribe())
    }

    fn reserve_capacity(&mut self) -> crate::BoxFuture<'_, ()> {
        // Set the refusal and release a prior slot synchronously: a biased
        // deadline may discard this future before it is ever polled.
        self.capacity = grapt_provider::AttemptCapacity::default();
        self.capacity_error = Some(AttemptAdmissionRefusal::Saturated {
            detail: "the bounded provider slot wait ended before a reservation was acquired".into(),
        });
        Box::pin(async move {
            match capacity::reserve(
                &self.opener,
                self.capacity_observer.clone(),
                &self.capacity_progress,
                self.child_capacity,
            )
            .await
            {
                Ok(capacity) => {
                    self.capacity = capacity;
                    self.capacity_error = None;
                }
                Err(error) => self.capacity_error = Some(capacity::refusal(error)),
            }
        })
    }

    fn context_preparation_progress(
        &self,
    ) -> Option<tokio::sync::watch::Receiver<crate::step::ContextPreparationStage>> {
        self.planner.context_preparation_progress()
    }

    fn prepare_context(
        &mut self,
        step: StepNumber,
        ordinal: u32,
        generation: HistoryGeneration,
    ) -> crate::BoxFuture<'_, AttemptPreparation<Self::Reader>> {
        Box::pin(async move {
            if self.plan_state.pending(step, ordinal, generation) {
                return self.admit(step, ordinal, generation).await;
            }
            self.plan_state.clear();
            match self.planner.refresh_context(step, generation).await {
                Ok(()) => self.admit(step, ordinal, generation).await,
                Err(error) => {
                    let (failure, continuity) = match error {
                        ContextPreparationFailure::Context(failure) => (failure, None),
                        ContextPreparationFailure::Continuity(failure) => (
                            grapt_types::ContextFailure::ContinuityUnavailable,
                            Some(failure),
                        ),
                    };
                    AttemptPreparation::refused(AttemptAdmissionRefusal::ContextUnavailable {
                        failure,
                        continuity,
                    })
                }
            }
        })
    }

    fn continue_on_idle(
        &mut self,
    ) -> crate::BoxFuture<'_, Result<bool, crate::step::ContextCleanupError>> {
        self.plan_state.clear();
        self.planner.continue_on_idle()
    }

    fn shutdown(&mut self) -> crate::BoxFuture<'_, Result<(), crate::step::ContextCleanupError>> {
        self.plan_state.clear();
        self.planner.shutdown()
    }

    fn discard_preparation(&mut self) {
        self.plan_state.clear();
        self.capacity = grapt_provider::AttemptCapacity::default();
        self.capacity_error = None;
    }

    fn finish_context(
        &mut self,
        cancelled: bool,
    ) -> crate::BoxFuture<'_, Result<(), crate::step::ContextCleanupError>> {
        if cancelled {
            self.plan_state.clear();
        }
        // A preparation that never reached its open must not keep the
        // transport's place from every other Session.
        self.capacity = grapt_provider::AttemptCapacity::default();
        self.planner.finish_context(cancelled)
    }

    /// The provider source admits an attempt through a durable gateway write,
    /// so it prepares only through [`AttemptSource::prepare_context`].
    fn prepare(
        &mut self,
        _step: StepNumber,
        _ordinal: u32,
        _generation: HistoryGeneration,
    ) -> AttemptPreparation<Self::Reader> {
        AttemptPreparation::refused(AttemptAdmissionRefusal::StoreRefused {
            detail: "the provider source admits attempts only through prepare_context".to_owned(),
        })
    }

    fn begin_step(&mut self, terminal: StepTerminalHandoff) {
        self.plan_state.clear();
        {
            let mut binding = compaction::lock(&self.compaction);
            *binding = CompactionBinding {
                terminal: Some(terminal.clone()),
                epoch: binding.epoch.wrapping_add(1),
                alternate: binding.alternate.take(),
                ..CompactionBinding::default()
            };
        }
        self.terminal = Some(terminal);
    }

    fn receipt_settlement(&self) -> Option<ProviderReceiptSettlement> {
        Some(ProviderReceiptSettlement {
            ledger: self.ledger.clone(),
            ceiling: self.ceiling,
        })
    }
}

/// The opener's [`AttemptReader`] with exactly ONE opening marker suppressed:
/// the one at POSITION ONE. The supervisor opens the attempt itself, so a
/// first-SEEN `AttemptOpened` that is not FIRST is not the marker; suppressing
/// it would hide a malformed stream from the `AlreadyOpened` validator. The
/// decision is made ONCE, and anything but `AttemptOpened` at position one
/// means the stream never opened — which outranks whatever class it claimed.
#[allow(
    missing_debug_implementations,
    reason = "it owns the opener's reader, whose staged arm carries the authorization header"
)]
pub struct ProviderStreamReader {
    inner: AttemptReader,
    activity: Option<grapt_provider::ProviderActivityObserver>,
    error_observer: Option<(Arc<dyn ProviderErrorObserver>, PhysicalAttemptId)>,
    opening_decided: bool,
    fallback_status: Option<Arc<std::sync::atomic::AtomicU16>>,
    spend: Option<crate::spend_budget::ProviderCallSpend>,
}

impl ProviderStreamReader {
    fn new(inner: AttemptReader) -> Self {
        Self {
            inner,
            activity: None,
            error_observer: None,
            opening_decided: false,
            fallback_status: None,
            spend: None,
        }
    }
}

impl ProviderReader for ProviderStreamReader {
    fn observe_activity(&mut self, observer: grapt_provider::ProviderActivityObserver) {
        self.activity = Some(observer);
    }

    async fn next(&mut self) -> Option<AttemptFragment> {
        loop {
            if let Some(spend) = &mut self.spend {
                spend.started();
            }
            let fragment = self
                .inner
                .next_fragment_observing(self.activity.as_ref())
                .await;
            if let Some((status, target)) = self
                .inner
                .take_http_refusal()
                .zip(self.fallback_status.as_ref())
            {
                target.store(status, std::sync::atomic::Ordering::Relaxed);
            }
            if let Some(AttemptFragment::ProviderTerminal { usage, .. }) = &fragment {
                if let Some(spend) = self.spend.take() {
                    spend.finish(usage.as_ref());
                }
            }
            if let Some(detail) = self.inner.take_error_detail() {
                if let Some((observer, attempt)) = &self.error_observer {
                    observer.observe(attempt.clone(), detail).await;
                }
            }
            if self.opening_decided {
                return fragment;
            }
            self.opening_decided = true;
            match fragment {
                // `continue`, never a direct await of the next fragment: every
                // fragment after the decision must leave through the ONE
                // forward above, or a mutant of that forward is unreachable
                // for the first content fragment and its row survives green.
                Some(AttemptFragment::AttemptOpened) => continue,
                Some(_) => {
                    return Some(AttemptFragment::ProviderFailure {
                        class: ProviderFailureClass::InvalidProviderOutput,
                        classification: None,
                        diagnostic: None,
                        message:
                            "provider stream did not open: first fragment was not AttemptOpened"
                                .to_owned(),
                        state: AdapterState::none(),
                    })
                }
                None => return None,
            }
        }
    }
}

#[cfg(test)]
mod tests;
