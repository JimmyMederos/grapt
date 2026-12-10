//! The concrete production [`SessionApplication`]: the Session Inbox, the
//! Step driver, the Session store, and the Location service map wired into one
//! adapter the [`SessionCoordinator`](crate::SessionCoordinator) can drive.
//! The coordinator resolves placement through the session store and service
//! map when a drain starts. Steers promote at the next safe step boundary.
//! Queued input stays pending until the session would become idle. Promotion
//! resets the selected agent's step allowance once for each batch.
//! # One drain, one Location: [`RuntimeDrain`]
//! [`SessionApplication::begin_drain`] reads the Session's seed, canonicalizes
//! it to a [`LocationId`], resolves that Location's runtime through the service
//! map, and hands back a context that OWNS the resolved
//! `Arc<`[`LocationRuntime`]`>` for the drain's whole life.
//! Nothing below it may resolve again. An earlier version of this adapter
//! called [`LocationServiceMap::get`] once per promotion, which is not a cache
//! question: two resolutions of one drain's placement are two chances to
//! disagree, and a drain that promoted three inputs could run them on three
//! different runtimes. Everything Location-scoped — projected history, model,
//! tools, permissions — is reached through the one resolved runtime.
//! The Location therefore boots when the drain starts, not when a prompt is
//! admitted. Admission never touches this seam at all: the inbox is
//! Session-scoped durable state in the one store, so admitting work into a
//! Session whose Location has never run boots nothing.
//! # A drain's boundaries are Steps, not promotions
//! [`SessionApplication::advance`] runs exactly ONE logical Step and returns.
//! A Step that ends still calling tools returns [`RunOutcome::Continue`], the
//! coordinator promotes every pending steer, and the continuation is built from
//! history reloaded after those promotions. Hiding the whole chain inside one
//! call made `Continue` dead and made a steer arriving mid-chain wait for the
//! entire tool loop to finish — the exact behaviour the delivery law forbids.
//! What a promotion does to the chain lives here rather than in the
//! coordinator:
//! - No chain in flight: the promotion's own position in projected history is
//!   verified and the Location opens a chain at that cursor.
//! - Chain in flight: the promotion is a steer joining it. Nothing is reopened,
//!   because its durable user message is already committed — the reload before
//!   the next Step is what makes it model-visible.
//!
//! Either way the promotion is admitted to the chain's current step-allowance
//! BATCH, and a batch is granted its allowance exactly once. The batch is a
//! structural boundary — it opens on admission and closes when a Step is taken
//! against it — rather than a convention resting on the reset happening to be a
//! no-op the second time.
//! # Promotion is transactional and one-at-a-time
//! Each eligibility pass promotes AT MOST ONE durable input
//! ([`Inbox::promote_next`]) inside one immediate transaction that also projects
//! the user message. A batch is several such passes at one boundary, never one
//! transaction spanning several inputs.
//! Before a chain is opened, the adapter re-reads the promotion's own position
//! in projected history. A promotion that is not there is a typed failure: a
//! Step must never be built on a transcript boundary that did not commit.
//! # One stream per physical attempt
//! This adapter does not re-prove contract rule 1 — [`StepDriver`] enforces it
//! through the sealed [`crate::AttemptPreparation`] that [`AttemptSource::prepare`]
//! returns. The adapter's obligation is to use one [`AttemptSource`] for the
//! whole chain; until a later authenticated join it has no sealed continuation,
//! so every public attempt source fails closed before any identity or stream.
//! # No legacy loop, and no implicit retry
//! An interrupt ends the chain with no further Step, and a failed Step
//! propagates rather than being retried here — the retry law lives inside
//! [`StepDriver`] and stops at its policy bound.

use std::sync::Arc;

use grapt_provider::NormalizedFinish;
use grapt_session::inbox::{InboxError, InboxGateway, LentInbox, PromoteScope};
use grapt_session::{SessionStore, SessionStoreError};
use grapt_store::artifact::ArtifactStore;
use grapt_store::gateway::GatewayError;
use grapt_store::FencedWriter;
use grapt_types::{
    LocationId, PendingInputId, ProviderCompletionDisposition, SessionId, StepNumber,
    StepTerminalReason,
};

use crate::coordinator::{
    Boundary, CoordinatorError, Placement, Promotion, RunOutcome, SessionApplication,
};
use crate::owner::AttemptOwner;
use crate::residency::Cancellation;
use crate::settlement::{StepSettlementContext, StepSettlementOwner};
use crate::step::{
    AttemptSource, HistorySource, StepDriver, StepPolicy, StepResult, StepTerminalHandoff,
};
use crate::supervisor::{BoxFuture, ToolRunner};
use crate::tool_protocol::{GovernedToolExecutor, GovernedToolRunner};

mod allowance;
mod run_budget;

pub use allowance::StepAllowance;
use allowance::{AllowanceExhausted, AllowanceLedger};

/// Where a promoted input sits in projected history.
///
/// Carried explicitly so the Location runtime builds its history at or after
/// the promotion, rather than being told "the latest" and hoping the write it
/// depends on has landed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct HistoryCursor(u64);

impl HistoryCursor {
    pub fn new(value: u64) -> Self {
        Self(value)
    }
    pub fn value(self) -> u64 {
        self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LocationError {
    /// The map has no runtime for this Location and could not make one. A
    /// Session whose placement cannot be served does not run.
    #[error("no Location runtime for {location}: {reason}")]
    Unavailable { location: String, reason: String },
    /// The Location is served, but this Session's Step could not be built.
    #[error("Location {location} could not open a Step for {session}: {reason}")]
    Refused {
        location: String,
        session: String,
        reason: String,
    },
}

/// One Location's execution services: everything a Step needs that is scoped
/// to where the work runs.
///
/// The associated types are concrete rather than boxed on purpose. A
/// [`ProviderReader`](crate::supervisor::ProviderReader) is created by a
/// one-shot factory and a [`HistorySource`] is `&mut`-driven across a Step;
/// erasing them would put a trait object between the driver and the two seams
/// whose exact ownership the contract cares about.
pub trait LocationRuntime: Send + Sync + 'static {
    type Attempts: AttemptSource + Send;
    type History: HistorySource + Send;
    type Tools: ToolRunner;
    type Owner: AttemptOwner + Send;

    /// A location's selected-agent cap narrows the admitted input's own bound.
    fn input_step_limit(
        &self,
        _session: &SessionId,
    ) -> Result<Option<std::num::NonZeroU32>, LocationError> {
        Ok(None)
    }

    /// Notify live listeners when pending inputs changed without a promotion
    /// (for example, when stale synthetic resume inputs were retired).
    fn notify_pending_inputs_changed(&self, _session: &SessionId) {}

    /// Open the Step chain for a promotion that found no chain in flight.
    ///
    /// Called after the promotion is durable and after its position in
    /// projected history has been verified. The returned history must already
    /// be loaded at or after `cursor`: the first Step of this chain is built
    /// from it without a further reload, unless another input joins the chain
    /// before that Step runs.
    ///
    /// A Location whose owner writes the Session's facts elects the Session
    /// writer through `gateway` (see [`crate::SessionWriter::elect`]) after
    /// its local setup refusals, so those never take the Session from a
    /// rightful writer. The election commits on its own; a refusal after it
    /// leaves the epoch moved.
    fn open_chain(
        &self,
        session: &SessionId,
        promotion: &Promotion,
        cursor: HistoryCursor,
        gateway: InboxGateway,
    ) -> impl std::future::Future<Output = Result<StepChain<Self>, LocationError>> + Send;
}

/// The per-chain inputs the driver consumes, owned for the whole chain.
///
/// One [`AttemptSource`] serves every Step of the chain, so attempt identities
/// stay unique across retries and continuations alike.
#[derive(Debug)]
pub struct StepChain<L: LocationRuntime + ?Sized> {
    /// The first durable Step number this chain owns. A new chain for an
    /// existing Session continues after its last terminal rather than
    /// colliding with Step one from an earlier prompt.
    pub initial_step: StepNumber,
    pub attempts: L::Attempts,
    pub history: L::History,
    pub tools: Arc<L::Tools>,
    pub owner: L::Owner,
    /// The Session writer this chain elected. Every Step terminal and attempt
    /// receipt of the chain is fenced by it, never by whatever epoch the store
    /// instance holds when the Step runs.
    pub writer: FencedWriter,
}

/// Non-test Location composition that replaces every caller-supplied tool
/// runner with the one governed, currently fail-closed protocol.
#[derive(Debug)]
pub struct GovernedLocationRuntime<L, E, S> {
    inner: Arc<L>,
    tools: Arc<GovernedToolRunner<E, S>>,
}

impl<L, E, S> LocationRuntime for GovernedLocationRuntime<L, E, S>
where
    L: LocationRuntime,
    E: GovernedToolExecutor<S>,
    S: ArtifactStore + Send + Sync + 'static,
{
    type Attempts = L::Attempts;
    type History = L::History;
    type Tools = GovernedToolRunner<E, S>;
    type Owner = L::Owner;

    fn input_step_limit(
        &self,
        session: &SessionId,
    ) -> Result<Option<std::num::NonZeroU32>, LocationError> {
        self.inner.input_step_limit(session)
    }

    fn notify_pending_inputs_changed(&self, session: &SessionId) {
        self.inner.notify_pending_inputs_changed(session);
    }

    async fn open_chain(
        &self,
        session: &SessionId,
        promotion: &Promotion,
        cursor: HistoryCursor,
        gateway: InboxGateway,
    ) -> Result<StepChain<Self>, LocationError> {
        let StepChain {
            initial_step,
            attempts,
            history,
            tools: _,
            owner,
            writer,
        } = self
            .inner
            .open_chain(session, promotion, cursor, gateway)
            .await?;
        Ok(StepChain {
            initial_step,
            attempts,
            history,
            tools: Arc::clone(&self.tools),
            owner,
            writer,
        })
    }
}

/// Resolves a Location to its runtime. Keyed and lazy: a Location's services
/// boot when a drain starts on it, never when a prompt is admitted.
pub trait LocationServiceMap: Send + Sync + 'static {
    type Runtime: LocationRuntime;

    fn get(&self, location: &LocationId) -> Result<Arc<Self::Runtime>, LocationError>;
}

/// Production map adapter that makes the fail-closed governed runner
/// structural for every resolved Location.
#[derive(Debug)]
pub struct GovernedLocationServiceMap<M, E, S> {
    inner: Arc<M>,
    tools: Arc<GovernedToolRunner<E, S>>,
}

impl<M, E, S> LocationServiceMap for GovernedLocationServiceMap<M, E, S>
where
    M: LocationServiceMap,
    E: GovernedToolExecutor<S>,
    S: ArtifactStore + Send + Sync + 'static,
{
    type Runtime = GovernedLocationRuntime<M::Runtime, E, S>;

    fn get(&self, location: &LocationId) -> Result<Arc<Self::Runtime>, LocationError> {
        Ok(Arc::new(GovernedLocationRuntime {
            inner: self.inner.get(location)?,
            tools: Arc::clone(&self.tools),
        }))
    }
}

pub use crate::settlement::{Clock, EventIds};

/// How far a chain has got. Diagnostics only: a drain never exposes the
/// provider-side state of a chain in flight, just its progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChainProgress {
    next_step: u32,
    steps_run: u32,
    spent: u32,
    allowance: Option<u32>,
    /// How many batches this chain has granted an allowance to — one per user
    /// turn it has answered.
    grants: u32,
}

/// One chain of Steps answering the inputs promoted into it.
struct ActiveChain<L: LocationRuntime + ?Sized> {
    attempts: L::Attempts,
    history: L::History,
    tools: Arc<L::Tools>,
    /// Moved into the driver for the duration of a Step and returned. It is
    /// `None` only between those two points, which nothing else can observe;
    /// finding it absent is a typed failure rather than a panic.
    owner: Option<L::Owner>,
    /// 1-based number of the NEXT Step in this chain.
    next_step: u32,
    /// Steps already run. A chain that has run one owes a reload before the
    /// next.
    steps_run: u32,
    /// A user input joined after history was loaded, so the next Step must
    /// reload even if none has run yet. Without this a steer promoted into a
    /// brand-new chain's batch would be invisible to that chain's first Step.
    joined_since_load: bool,
    /// None: no step allowance, so the chain runs until the model stops
    /// calling tools, the user interrupts, or a Step fails.
    allowance: Option<AllowanceLedger>,
    run_budget: Option<run_budget::RunBudget>,
    spend_budget: Option<crate::spend_budget::SpendBudget>,
    /// The Session writer the chain elected; see [`StepChain::writer`].
    writer: FencedWriter,
}

impl<L: LocationRuntime> ActiveChain<L> {
    fn open(
        chain: StepChain<L>,
        allowance: Option<StepAllowance>,
        maximum: Option<std::num::NonZeroU32>,
    ) -> Self {
        let next_step = initial_step_value(chain.initial_step);
        Self {
            attempts: chain.attempts,
            history: chain.history,
            tools: chain.tools,
            owner: Some(chain.owner),
            next_step,
            steps_run: 0,
            joined_since_load: false,
            allowance: allowance.map(AllowanceLedger::new),
            run_budget: maximum.map(run_budget::RunBudget::new),
            spend_budget: None,
            writer: chain.writer,
        }
    }

    fn can_continue(&self) -> bool {
        self.run_budget
            .as_ref()
            .is_none_or(|budget| budget.spent < budget.granted)
            && self
                .allowance
                .as_ref()
                .is_none_or(|ledger| ledger.spent < ledger.allowance.value())
            && self
                .spend_budget
                .as_ref()
                .is_none_or(|budget| budget.check().is_ok())
    }

    fn progress(&self) -> ChainProgress {
        ChainProgress {
            next_step: self.next_step,
            steps_run: self.steps_run,
            spent: self.allowance.as_ref().map_or(0, |ledger| ledger.spent),
            allowance: self
                .allowance
                .as_ref()
                .map(|ledger| ledger.allowance.value()),
            grants: self.allowance.as_ref().map_or(0, |ledger| ledger.grants),
        }
    }
}

fn initial_step_value(step: StepNumber) -> u32 {
    step.value()
}

/// One drain's owned context: its placement, the Location runtime serving that
/// placement, and the Step chain in flight.
///
/// Constructed only by [`RuntimeApplication::begin_drain`] and never cloned:
/// one drain, one Location, one chain over the Session's transcript.
pub struct RuntimeDrain<L: LocationRuntime> {
    session: SessionId,
    placement: Placement,
    runtime: Arc<L>,
    gateway: InboxGateway,
    ids: Arc<dyn EventIds>,
    clock: Arc<dyn Clock>,
    chain: Option<ActiveChain<L>>,
    spend_scope: Option<crate::SpendBudgetScope>,
    /// Set while a Step or promotion awaits and cleared when it returns. Still
    /// set on entry means a caller dropped one mid-flight: see
    /// [`CoordinatorError::DrainAbandoned`].
    in_flight: bool,
}

/// Written by hand rather than derived: the Location runtime and a chain's
/// provider-side state are not diagnostics, and requiring them to be `Debug`
/// would put that bound on every Location implementation.
impl<L: LocationRuntime> std::fmt::Debug for RuntimeDrain<L> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeDrain")
            .field("session", &self.session)
            .field("placement", &self.placement)
            .field("chain", &self.chain.as_ref().map(ActiveChain::progress))
            .finish()
    }
}

impl<L: LocationRuntime> RuntimeDrain<L> {
    /// Bind the scope held by this drain's authenticated execution owner.
    pub fn with_spend_scope(mut self, scope: Option<crate::SpendBudgetScope>) -> Self {
        self.spend_scope = scope;
        self
    }

    /// The placement this drain resolved. Read-only: there is no seam here for
    /// resolving a second one.
    pub fn placement(&self) -> &Placement {
        &self.placement
    }

    pub fn session(&self) -> &SessionId {
        &self.session
    }

    fn run_failure(&self, reason: String) -> CoordinatorError {
        CoordinatorError::Run {
            session: self.session.as_str().to_owned(),
            reason,
        }
    }

    /// Run one logical Step, then decide whether the chain survives it.
    ///
    /// Only [`RunOutcome::Continue`] keeps a chain: a terminal, an interrupt
    /// and a failure all end it, which is what stops the coordinator offering a
    /// Step for a chain that is over.
    async fn step(
        &mut self,
        policy: StepPolicy,
        cancellation: Cancellation,
    ) -> Result<RunOutcome, CoordinatorError> {
        self.enter()?;
        let outcome = self.step_and_close(policy, cancellation).await;
        self.in_flight = false;
        outcome
    }

    /// Refuse a drain a dropped Step or promotion left half-advanced. See
    /// [`CoordinatorError::DrainAbandoned`].
    pub fn ensure_usable(&self) -> Result<(), CoordinatorError> {
        if self.in_flight {
            return Err(CoordinatorError::DrainAbandoned {
                session: self.session.clone(),
            });
        }
        Ok(())
    }

    /// Mark an operation in flight on a usable drain.
    fn enter(&mut self) -> Result<(), CoordinatorError> {
        self.ensure_usable()?;
        self.in_flight = true;
        Ok(())
    }

    async fn maybe_continue_on_idle(
        &mut self,
        deadline: std::time::Duration,
    ) -> Result<bool, CoordinatorError> {
        let Some(chain) = self.chain.as_mut() else {
            return Ok(false);
        };
        match tokio::time::timeout(deadline, chain.attempts.continue_on_idle()).await {
            Ok(Ok(should_continue)) => Ok(should_continue),
            Ok(Err(error)) => Err(CoordinatorError::RunFailure {
                session: self.session.as_str().to_owned(),
                source: crate::SharedError::erased(error),
            }),
            Err(_) => {
                Err(self.run_failure("context owner stop continuation deadline exceeded".into()))
            }
        }
    }

    async fn step_and_close(
        &mut self,
        policy: StepPolicy,
        cancellation: Cancellation,
    ) -> Result<RunOutcome, CoordinatorError> {
        let cleanup_deadline = policy.no_progress_timeout();
        let cancel = cancellation.signal();
        let mut outcome = self.run_step(policy, cancellation).await;
        if matches!(outcome, Ok(RunOutcome::Idle))
            && cancel.borrow().is_none()
            && self.chain.as_ref().is_some_and(ActiveChain::can_continue)
        {
            match self.maybe_continue_on_idle(cleanup_deadline).await {
                Ok(true) => return Ok(RunOutcome::Continue),
                Ok(false) => {}
                Err(error) => outcome = Err(error),
            }
        }
        if !matches!(outcome, Ok(RunOutcome::Continue)) {
            let closed = match self.chain.as_mut() {
                Some(chain) => {
                    tokio::time::timeout(cleanup_deadline, chain.attempts.shutdown()).await
                }
                None => Ok(Ok(())),
            };
            self.chain = None;
            match closed {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    if outcome.is_ok() {
                        return Err(CoordinatorError::RunFailure {
                            session: self.session.as_str().to_owned(),
                            source: crate::SharedError::erased(error),
                        });
                    }
                    grapt_tools::diagnostics::report(format!(
                        "session {}: context owner shutdown failed after step error: {error}",
                        self.session.as_str(),
                    ));
                }
                Err(_) => {
                    if outcome.is_ok() {
                        return Err(
                            self.run_failure("context owner shutdown deadline exceeded".into())
                        );
                    }
                    grapt_tools::diagnostics::report(format!(
                        "session {}: context owner shutdown deadline exceeded after step error",
                        self.session.as_str(),
                    ));
                }
            }
        }
        outcome
    }

    async fn run_step(
        &mut self,
        policy: StepPolicy,
        cancellation: Cancellation,
    ) -> Result<RunOutcome, CoordinatorError> {
        let mut cancel = cancellation.signal();
        let session = self.session.clone();
        let ids = Arc::clone(&self.ids);
        let clock = Arc::clone(&self.clock);
        let failure = |reason: String| CoordinatorError::Run {
            session: session.as_str().to_owned(),
            reason,
        };
        let Some(chain) = self.chain.as_mut() else {
            return Err(failure(
                "a Step was asked for while no chain was in flight".to_owned(),
            ));
        };
        let index = chain.next_step;

        if chain.steps_run > 0 {
            // An interrupt that lands between Steps must not buy another one.
            // Checked before the reload as well as before the Step, so a
            // cancelled chain does no further store work either.
            if cancel.borrow_and_update().is_some() {
                return Ok(RunOutcome::Interrupted);
            }
        }

        if let Some(budget) = &chain.spend_budget {
            budget.check()?;
        }
        Self::reload_step_history(chain, index, failure)?;

        // Only opt-in caps stop a chain: an input's or agent's step maximum,
        // and an allowance a caller composed (spent per Step, reset per input).
        if let Some(budget) = chain.run_budget.as_mut() {
            budget.spend(&session)?;
        }
        if let Some(ledger) = chain.allowance.as_mut() {
            ledger
                .take()
                .map_err(|AllowanceExhausted| CoordinatorError::StepBudgetExhausted {
                    session: session.clone(),
                    policy: ledger.allowance.policy().clone(),
                    spent: ledger.spent,
                    granted: ledger.allowance.value(),
                })?;
        }

        let step =
            StepNumber::new(index).ok_or_else(|| failure("step numbers are 1-based".to_owned()))?;
        // The chain's own writer, never the epoch the store instance holds
        // now: a chain another writer superseded must be fenced, not settle
        // under the newer epoch.
        let writer = chain.writer;
        // These are Step coordinates, not attempt or terminal coordinates.
        // Capture each authority exactly once after the Step is admitted and
        // before `StepDriver` can open its first provider reader. The terminal
        // identity is minted into locals FIRST because it has two consumers
        // that must agree byte-for-byte: the settlement context that commits
        // the terminal, and the attempt source whose durable receipts persist
        // it at reserve.
        let terminal_event = ids.mint();
        let terminal_created_ms = clock.now_ms();
        let settlement = StepSettlementContext::new(
            session.clone(),
            step,
            terminal_event.clone(),
            terminal_created_ms,
            writer,
            Arc::clone(&ids),
            Arc::clone(&clock),
        );
        // Handed over BEFORE the driver runs, so the source can fail closed on
        // a prepare whose Step it was never told about.
        chain.attempts.begin_step(
            StepTerminalHandoff::new(step, terminal_event, terminal_created_ms, writer)
                .with_spend_budget(chain.spend_budget.clone()),
        );
        let mut owner = chain
            .owner
            .take()
            .ok_or_else(|| failure(format!("step {index} has no attempt owner")))?;
        owner
            .begin_step(step)
            .await
            .map_err(|error| failure(format!("step {index} owner preparation failed: {error}")))?;

        let owner = StepSettlementOwner::new(owner, self.gateway.clone(), settlement)
            .with_receipts(chain.attempts.receipt_settlement());
        let (returned, report) = StepDriver::run(
            step,
            policy,
            &mut chain.attempts,
            &mut chain.history,
            Arc::clone(&chain.tools),
            owner,
            cancellation,
        )
        .await;
        chain.owner = Some(returned.into_inner());
        chain.steps_run += 1;
        chain.next_step = index.saturating_add(1);
        chain.attempts.output_continuation(false);

        let preserve_failure = match &report.result {
            StepResult::OwnerRejected { .. } => true,
            StepResult::Failed { failure } => matches!(
                failure.reason(),
                StepTerminalReason::Interrupted { .. } | StepTerminalReason::DurabilityFailure
            ),
            StepResult::Ended { .. } | StepResult::AdmissionRefused { .. } => false,
        };
        if !preserve_failure {
            if let Some(budget) = &chain.spend_budget {
                budget.check()?;
            }
        }
        Self::route_step_result(&mut chain.attempts, &session, index, report.result)
    }

    fn reload_step_history(
        chain: &mut ActiveChain<L>,
        index: u32,
        failure: impl Fn(String) -> CoordinatorError,
    ) -> Result<(), CoordinatorError> {
        // Reload projected history BEFORE the durable continuation: the
        // previous Step's tool terminals and any input promoted since this
        // chain loaded are model-visible facts, and a Step built from history
        // that predates them would ask the model to answer with them hidden.
        if chain.steps_run > 0 || chain.joined_since_load {
            let previous = chain.history.generation();
            let reloaded = chain.history.reload().map_err(|error| {
                failure(format!(
                    "history reload before step {index} failed: {}",
                    error.reason
                ))
            })?;
            // A generation that stood still means the reload did not deliver
            // the facts this Step depends on. Continuing anyway would re-ask
            // the model with the same history and could loop.
            if reloaded <= previous {
                return Err(failure(format!(
                    "history reload before step {index} returned generation {} which does not advance past {}",
                    reloaded.value(),
                    previous.value()
                )));
            }
            chain.joined_since_load = false;
        }

        Ok(())
    }

    fn route_step_result(
        attempts: &mut L::Attempts,
        session: &SessionId,
        index: u32,
        result: StepResult,
    ) -> Result<RunOutcome, CoordinatorError> {
        let failure = |reason: String| CoordinatorError::Run {
            session: session.as_str().to_owned(),
            reason,
        };
        match result {
            StepResult::Ended { finish } => {
                Self::route_step_finish(attempts, index, finish, failure)
            }
            // The user stopped the chain: no retry, no further promotion, and
            // not an error — the Step terminal is already durable. This is a
            // typed match on the reason the driver wrote, so a watchdog stall
            // (`ProviderFailure { NoProgressTimeout }`) can no longer reach it,
            // which is exactly what the `aborted` string comparison allowed.
            StepResult::Failed { failure: step }
                if matches!(step.reason(), StepTerminalReason::Interrupted { .. }) =>
            {
                Ok(RunOutcome::Interrupted)
            }
            StepResult::Failed { failure: step } => {
                let reason = format!(
                    "step {index} failed: {:?}: {}",
                    step.reason(),
                    step.detail().as_str()
                );
                Err(match step.reason() {
                    StepTerminalReason::ProviderFailure {
                        class: grapt_types::ProviderFailureClass::Quota,
                    } => CoordinatorError::ProviderLimit {
                        session: session.clone(),
                        reset: match step.diagnostic() {
                            Some(grapt_types::failure_diagnostic::StepFailureDiagnostic::ProviderLimit { reset }) => reset,
                            _ => None,
                        },
                    },
                    // The detail names the status, the code and a redacted
                    // excerpt, so it is quoted rather than flattened into an
                    // opaque reason. Everything else keeps its existing path.
                    StepTerminalReason::ProviderFailure { .. } => {
                        CoordinatorError::ProviderFailed {
                            session: session.clone(),
                            summary: step.detail().as_str().to_owned(),
                        }
                    }
                    StepTerminalReason::ContextFailure { failure: context } => {
                        CoordinatorError::Context {
                            session: session.clone(),
                            failure: *context,
                            continuity: None,
                            reason,
                        }
                    }
                    _ => failure(reason),
                })
            }
            // The store refused a fact. Nothing downstream may proceed on
            // unwritten state, and it must not be relabelled as a provider
            // failure.
            StepResult::OwnerRejected { error } => Err(failure(format!(
                "step {index} owner refused: {}",
                error.reason
            ))),
            StepResult::AdmissionRefused {
                refusal,
                failure: step,
            } => {
                match &refusal {
                    crate::AttemptAdmissionRefusal::Saturated { .. } => {
                        return Err(CoordinatorError::ProviderCapacity {
                            session: session.clone(),
                            detail: step.detail().clone(),
                        });
                    }
                    crate::AttemptAdmissionRefusal::CapacityBusy => {
                        return Err(CoordinatorError::ContextCapacity {
                            session: session.clone(),
                        });
                    }
                    _ => {}
                }
                let reason = format!("step {index} attempt admission refused: {refusal}");
                Err(match step.reason() {
                    StepTerminalReason::ContextFailure { failure: context } => {
                        CoordinatorError::Context {
                            session: session.clone(),
                            failure: *context,
                            continuity: match &refusal {
                                crate::AttemptAdmissionRefusal::ContextUnavailable {
                                    continuity,
                                    ..
                                } => *continuity,
                                _ => None,
                            },
                            reason,
                        }
                    }
                    _ => failure(reason),
                })
            }
        }
    }

    fn route_step_finish(
        attempts: &mut L::Attempts,
        index: u32,
        finish: grapt_provider::FinishReason,
        failure: impl Fn(String) -> CoordinatorError,
    ) -> Result<RunOutcome, CoordinatorError> {
        match finish.normalize() {
            NormalizedFinish::Completed {
                completion: ProviderCompletionDisposition::AssertedContinue,
            } => {
                // The model asked for tools and the supervisor settled
                // them. Feeding the results back is a new Step, taken after
                // the coordinator has had its boundary.
                Ok(RunOutcome::Continue)
            }
            // The model asserted it was done. That ends the owned Step
            // chain and nothing more: it does not settle an objective.
            NormalizedFinish::Completed {
                completion: ProviderCompletionDisposition::AssertedComplete,
            } => Ok(RunOutcome::Idle),
            // The provider said nothing about why it stopped. The fallback
            // is "no unsettled work", which is the same disposition-free
            // reading the code had before typing — kept deliberately.
            NormalizedFinish::Completed {
                completion: ProviderCompletionDisposition::Unstated,
            } => Ok(RunOutcome::Idle),
            // Retain the partial answer, then pass through the coordinator's
            // ordinary boundary before another Step. Each physical attempt,
            // including retries and compaction, keeps its existing receipts.
            NormalizedFinish::Completed {
                completion: ProviderCompletionDisposition::Truncated,
            } => {
                if !attempts.output_continuation(true) {
                    return Err(failure(format!(
                        "step {index} was truncated at the provider output ceiling; \
                     this source cannot retain and continue the partial answer"
                    )));
                }
                Ok(RunOutcome::Continue)
            }
            // A finish that is failure-shaped rather than a disposition.
            NormalizedFinish::Failed { class } => Err(failure(format!(
                "step {index} finished with a provider failure: {class:?}"
            ))),
        }
    }
}

/// The production application seam.
///
/// The drain path reaches the inbox through [`InboxGateway`]: its work runs
/// in `Send + 'static` closures, so no store borrow or guard survives an
/// `.await`.
#[derive(Debug)]
pub struct RuntimeApplication<M: LocationServiceMap> {
    gateway: InboxGateway,
    locations: Arc<M>,
    ids: Arc<dyn EventIds>,
    clock: Arc<dyn Clock>,
    policy: StepPolicy,
    allowance: Option<StepAllowance>,
}

impl<M: LocationServiceMap> RuntimeApplication<M> {
    pub(crate) fn new_internal(
        gateway: InboxGateway,
        locations: Arc<M>,
        ids: Arc<dyn EventIds>,
        clock: Arc<dyn Clock>,
        policy: StepPolicy,
        allowance: Option<StepAllowance>,
    ) -> Self {
        Self {
            gateway,
            locations,
            ids,
            clock,
            policy,
            allowance,
        }
    }

    /// Compose a Location whose [`LocationRuntime::Tools`] is already adapted
    /// to the product's external authority owner.
    ///
    /// Runtime remains authority-neutral: this constructor does not receive a
    /// lease, permission decision, or issuer. The supplied Location must keep
    /// its concrete effect invocation inside that owner's consume-and-run
    /// closure; [`Self::new_governed`] remains the fail-closed fallback.
    pub fn new_authority_adapted(
        gateway: InboxGateway,
        locations: Arc<M>,
        ids: Arc<dyn EventIds>,
        clock: Arc<dyn Clock>,
        execution: (StepPolicy, Option<StepAllowance>),
    ) -> Self {
        let (policy, allowance) = execution;
        Self::new_internal(gateway, locations, ids, clock, policy, allowance)
    }

    /// The inbox interface this application's drains use.
    pub fn inbox_gateway(&self) -> &InboxGateway {
        &self.gateway
    }

    /// The Session's placement, from its durable seed.
    ///
    /// Placement is a fact about the Session, so it is read fresh at every
    /// drain start rather than cached across drains. No durable fact in the
    /// accepted evidence moves a Session after creation (see the scope note in
    /// this crate's witnesses), but a drain that re-read the seed is the seam
    /// where such a fact would take effect — one that cached it would not.
    async fn discover_placement(&self, session: &SessionId) -> Result<Placement, CoordinatorError> {
        let read = session.clone();
        let reference = self
            .gateway
            .read_store(move |store| SessionStore::over(store).placement(&read))
            .await
            .map_err(|error| gateway_error(session, &error))?;
        match reference {
            Ok(reference) => Ok(Placement {
                location: reference.canonical_id(),
            }),
            // The seed vanished between the existence check and here. That is
            // a truthful unknown Session, not a placement fault.
            Err(SessionStoreError::Unknown { session }) => {
                Err(CoordinatorError::UnknownSession { session })
            }
            Err(
                error @ (SessionStoreError::Corrupt { .. }
                | SessionStoreError::CorruptFork { .. }
                | SessionStoreError::CorruptDeletionJson { .. }
                | SessionStoreError::CorruptDeletion { .. }),
            ) => Err(CoordinatorError::PlacementStore {
                session: session.clone(),
                source: error.into(),
            }),
            Err(error @ SessionStoreError::Store { .. }) => Err(store_error(session, error)),
        }
    }

    /// Authorize and promote in one inbox job, with nothing between them. A
    /// false predicate or error leaves every pending input untouched. The caller owns the policy;
    /// runtime neither retains the predicate nor grants it any authority.
    /// Not cancel-safe; see [`SessionApplication::next_eligible`].
    pub async fn next_eligible_if(
        &self,
        drain: &mut RuntimeDrain<M::Runtime>,
        boundary: Boundary,
        authorize: impl for<'s> FnOnce(&LentInbox<'s>) -> Result<bool, CoordinatorError>
            + Send
            + 'static,
    ) -> Result<Option<Promotion>, CoordinatorError> {
        drain.enter()?;
        let outcome = self.promote(drain, boundary, authorize).await;
        drain.in_flight = false;
        outcome
    }

    async fn promote(
        &self,
        drain: &mut RuntimeDrain<M::Runtime>,
        boundary: Boundary,
        authorize: impl for<'s> FnOnce(&LentInbox<'s>) -> Result<bool, CoordinatorError>
            + Send
            + 'static,
    ) -> Result<Option<Promotion>, CoordinatorError> {
        let scope = match boundary {
            Boundary::Steer => PromoteScope::Steer,
            Boundary::Idle => PromoteScope::InputAtIdle,
        };
        let created_ms = self.clock.now_ms();
        let ids = Arc::clone(&self.ids);
        let session = drain.session.clone();
        let outcome = self
            .gateway
            .exclusive(move |inbox| {
                if !authorize(inbox)? {
                    return Ok(None);
                }
                let mut mint = move || ids.mint();
                inbox
                    .promote_next_with_retirement(&session, scope, &mut mint, created_ms)
                    .map(Some)
                    .map_err(|error| CoordinatorError::Inbox {
                        session: session.as_str().to_owned(),
                        reason: error.to_string(),
                    })
            })
            .await
            .map_err(|error| gateway_error(&drain.session, &error))??;
        let Some(outcome) = outcome else {
            return Ok(None);
        };
        let promoted = match outcome {
            grapt_session::inbox::PromoteOutcome::Promoted(promoted) => promoted,
            grapt_session::inbox::PromoteOutcome::RetiredOnly { .. } => {
                drain.runtime.notify_pending_inputs_changed(&drain.session);
                return Ok(None);
            }
            grapt_session::inbox::PromoteOutcome::Empty => return Ok(None),
        };
        let promotion = Promotion {
            input: PendingInputId::new(promoted.input),
            delivery: promoted.delivery,
        };
        self.join(drain, &promotion).await?;
        Ok(Some(promotion))
    }

    async fn begin_drain_now(
        &self,
        session: &SessionId,
    ) -> Result<RuntimeDrain<M::Runtime>, CoordinatorError> {
        let placement = self.discover_placement(session).await?;
        // The ONE resolution. Everything Location-scoped for this drain is
        // reached through the runtime it returns.
        let runtime = self.locations.get(&placement.location).map_err(|error| {
            CoordinatorError::Placement {
                session: session.as_str().to_owned(),
                reason: error.to_string(),
            }
        })?;
        Ok(RuntimeDrain {
            session: session.clone(),
            placement,
            runtime,
            gateway: self.gateway.clone(),
            ids: Arc::clone(&self.ids),
            clock: Arc::clone(&self.clock),
            chain: None,
            spend_scope: None,
            in_flight: false,
        })
    }

    /// Attach a durable promotion to the drain's chain.
    ///
    /// A promotion either opens the chain or joins the one in flight. Opening
    /// grants the first batch its step allowance; joining is admitted to the
    /// batch already in progress, which has been granted its own.
    async fn join(
        &self,
        drain: &mut RuntimeDrain<M::Runtime>,
        promotion: &Promotion,
    ) -> Result<(), CoordinatorError> {
        let session = drain.session.as_str().to_owned();
        let (read, message) = (drain.session.clone(), promotion.input.message().clone());
        let input = self
            .gateway
            .read(move |inbox| inbox.promoted_input(&read, &message))
            .await
            .map_err(|error| gateway_error(&drain.session, &error))?
            .map_err(|error| run_error(&drain.session, error))?;
        let maximum = grapt_session::inbox::admission::options::max_steps(input.metadata.as_ref())
            .map_err(|error| drain.run_failure(error.into()))?;
        let max_budget_usd =
            grapt_session::inbox::admission::options::max_budget_usd(input.metadata.as_ref())
                .map_err(|error| drain.run_failure(error.to_string()))?;
        let cursor = input.seq;
        let agent_maximum = drain
            .runtime
            .input_step_limit(&drain.session)
            .map_err(|error| drain.run_failure(error.to_string()))?;
        let maximum = match (maximum, agent_maximum) {
            (Some(input), Some(agent)) => Some(input.min(agent)),
            (input, agent) => input.or(agent),
        };
        if let Some(chain) = drain.chain.as_mut() {
            if max_budget_usd.is_some() {
                crate::SpendBudget::apply_limit(&mut chain.spend_budget, max_budget_usd);
                if let Some(scope) = &drain.spend_scope {
                    scope.publish(chain.spend_budget.clone());
                }
            }
            if let Some(maximum) = maximum {
                match chain.run_budget.as_mut() {
                    Some(budget) => budget.constrain(maximum),
                    None => chain.run_budget = Some(run_budget::RunBudget::new(maximum)),
                }
            }
            // A steer joining a chain in flight rebinds the chain's context
            // coordinate to it. Nothing is reopened: its user message is
            // already durable; the rebind plus the reload before the next
            // Step make it the current input of that Step's request, with
            // its own rows exact after it.
            chain
                .attempts
                .promote_input(promotion.input.message())
                .and_then(|()| chain.history.promote_input(promotion.input.message()))
                .map_err(|error| CoordinatorError::RunFailure {
                    session,
                    source: crate::SharedError::erased(error),
                })?;
            if let Some(ledger) = chain.allowance.as_mut() {
                ledger.admit_input();
            }
            // A new human steer supersedes the old answer-continuation cue.
            chain.attempts.output_continuation(false);
            chain.joined_since_load = true;
            return Ok(());
        }

        let opened = drain
            .runtime
            .open_chain(
                &drain.session,
                promotion,
                HistoryCursor::new(cursor),
                self.gateway.clone(),
            )
            .await
            .map_err(|error| drain.run_failure(error.to_string()))?;
        let mut chain = ActiveChain::open(opened, self.allowance.clone(), maximum);
        chain.spend_budget = drain
            .spend_scope
            .as_ref()
            .and_then(crate::SpendBudgetScope::inherited);
        crate::SpendBudget::apply_limit(&mut chain.spend_budget, max_budget_usd);
        if let Some(scope) = &drain.spend_scope {
            scope.publish(chain.spend_budget.clone());
        }
        drain.chain = Some(chain);
        Ok(())
    }
}

impl<M, E, S> RuntimeApplication<GovernedLocationServiceMap<M, E, S>>
where
    M: LocationServiceMap,
    E: GovernedToolExecutor<S>,
    S: ArtifactStore + Send + Sync + 'static,
{
    /// The sole public production constructor. The wrapped Location may supply
    /// attempts/history/ownership, but its tool runner is discarded and cannot
    /// bypass the governed no-issuer boundary.
    pub fn new_governed(
        gateway: InboxGateway,
        locations: Arc<M>,
        executor: Arc<E>,
        artifacts: Arc<S>,
        ids: Arc<dyn EventIds>,
        clock: Arc<dyn Clock>,
        execution: (StepPolicy, Option<StepAllowance>),
    ) -> Self {
        let (policy, allowance) = execution;
        let tools = Arc::new(GovernedToolRunner::new(executor, artifacts));
        Self::new_internal(
            gateway,
            Arc::new(GovernedLocationServiceMap {
                inner: locations,
                tools,
            }),
            ids,
            clock,
            policy,
            allowance,
        )
    }
}

fn run_error(session: &SessionId, error: InboxError) -> CoordinatorError {
    CoordinatorError::Run {
        session: session.as_str().to_owned(),
        reason: error.to_string(),
    }
}

/// The gateway did not run the work at all; like a failed read, that is a
/// store error, never an unknown Session.
fn gateway_error(session: &SessionId, error: &GatewayError) -> CoordinatorError {
    CoordinatorError::Inbox {
        session: session.as_str().to_owned(),
        reason: error.to_string(),
    }
}

fn store_error(session: &SessionId, error: SessionStoreError) -> CoordinatorError {
    CoordinatorError::InboxStore {
        session: session.clone(),
        source: error.into(),
    }
}

impl<M: LocationServiceMap> SessionApplication for RuntimeApplication<M> {
    type Drain = RuntimeDrain<M::Runtime>;

    fn session_exists<'a>(
        &'a self,
        session: &'a SessionId,
    ) -> BoxFuture<'a, Result<bool, CoordinatorError>> {
        Box::pin(async move {
            let read = session.clone();
            self.gateway
                .read_store(move |store| SessionStore::over(store).exists(&read))
                .await
                .map_err(|error| gateway_error(session, &error))?
                .map_err(|error| store_error(session, error))
        })
    }

    fn begin_drain<'a>(
        &'a self,
        session: &'a SessionId,
    ) -> BoxFuture<'a, Result<Self::Drain, CoordinatorError>> {
        Box::pin(self.begin_drain_now(session))
    }

    fn continuation_owed(&self, drain: &Self::Drain) -> bool {
        drain.chain.is_some()
    }

    fn next_eligible<'a>(
        &'a self,
        drain: &'a mut Self::Drain,
        boundary: Boundary,
    ) -> BoxFuture<'a, Result<Option<Promotion>, CoordinatorError>> {
        Box::pin(self.next_eligible_if(drain, boundary, |_| Ok(true)))
    }

    fn advance<'a>(
        &'a self,
        drain: &'a mut Self::Drain,
        cancellation: Cancellation,
    ) -> BoxFuture<'a, Result<RunOutcome, CoordinatorError>> {
        let policy = self.policy.clone();
        Box::pin(async move { drain.step(policy, cancellation).await })
    }
}

#[cfg(test)]
mod tests;
