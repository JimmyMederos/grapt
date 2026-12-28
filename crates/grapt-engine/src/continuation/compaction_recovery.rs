//! Why a compaction failed, and the last failure each Session's compactor reported.
//!
//! Copyright 2023-2026 SpaceXAI. Modified by Grapt: typed causes, bounded passive
//! session state, existing target identities and durable recovery observations.

use grapt_provider::{FailureClassification, ProviderFailureClass};
use grapt_runtime::supervisor::ProviderFailureDetail;
use grapt_types::{MessageId, SessionId};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

const MAX_SESSIONS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    Context,
    Authentication,
    Quota,
    UsageLimit {
        reset: Option<grapt_types::provider_limit::ProviderLimitReset>,
    },
    Transient,
    Other,
    NoProgress,
    DidNotFit,
    PayloadDidNotFit,
    Unfittable,
}

impl Cause {
    pub fn of_compaction(
        result: &Result<(), grapt_runtime::CompactionFailure>,
        transport: Option<Self>,
    ) -> Self {
        use grapt_runtime::CompactionFailure;
        match result {
            Err(
                CompactionFailure::NoProgress { .. }
                | CompactionFailure::NoProgressSource(_)
                | CompactionFailure::Repeated { .. },
            ) => Self::NoProgress,
            Err(CompactionFailure::DidNotFit { .. }) => Self::DidNotFit,
            Err(CompactionFailure::Unfittable { .. }) => Self::Unfittable,
            Ok(())
            | Err(
                CompactionFailure::Failed(_)
                | CompactionFailure::SourceFailed(_)
                | CompactionFailure::CommitFailed(_)
                | CompactionFailure::SettlementFailed { .. },
            ) => transport.unwrap_or(Self::Other),
        }
    }

    pub fn of(failure: Option<&ProviderFailureDetail>) -> Self {
        let Some(failure) = failure else {
            return Self::Other;
        };
        if failure.classification == Some(FailureClassification::ContextOverflow) {
            return Self::Context;
        }
        if let Some(FailureClassification::UsageLimit { reset }) = failure.classification {
            return Self::UsageLimit { reset };
        }
        match &failure.class {
            ProviderFailureClass::Authentication => Self::Authentication,
            ProviderFailureClass::QuotaExceeded => Self::Quota,
            // A 400 that names no context overflow is the request shape being
            // refused, not proof that this Session can never be compacted: the
            // cold summary is a different shape and the next input may fit.
            // `Transient` names it as retryable on the next input.
            ProviderFailureClass::InvalidRequest => Self::Transient,
            ProviderFailureClass::Transport
                if failure.classification == Some(FailureClassification::LocalPreparation) =>
            {
                Self::Other
            }
            class if class.is_retryable() => Self::Transient,
            _ => Self::Other,
        }
    }

    /// The cause of an attempt's terminal reason.
    ///
    /// [`Self::of`] reads the transport detail, which is absent for an attempt
    /// the Step's watchdog cancelled: its class travels in the terminal
    /// reason alone. Reading only the detail recorded a stalled summary as
    /// `Other`, which names it as a permanent failure. A
    /// slow prefill on a local route says nothing against the compaction, and
    /// the vocabulary already calls that class retry-eligible.
    pub fn of_reason(reason: &grapt_types::AttemptTerminalReason) -> Self {
        use grapt_types::{AttemptTerminalReason, ProviderFailureClass as Terminal};
        match reason {
            AttemptTerminalReason::ProviderFailure { class } => match class {
                Terminal::Authentication => Self::Authentication,
                Terminal::Quota => Self::Quota,
                // Same reading as [`Self::of`]: a refused request shape says
                // nothing permanent about this Session's compaction.
                Terminal::InvalidRequest => Self::Transient,
                class if class.is_retry_eligible() => Self::Transient,
                _ => Self::Other,
            },
            AttemptTerminalReason::ContextFailure { .. } => Self::Context,
            // An interrupt is nobody's failure, and says nothing about this
            // compaction; the Step ends and the next input retries.
            AttemptTerminalReason::Interrupted { .. } => Self::Transient,
            AttemptTerminalReason::ProviderEnded { .. } => Self::Other,
            AttemptTerminalReason::AuthorityRefused { .. }
            | AttemptTerminalReason::DurabilityFailure
            | AttemptTerminalReason::ProcessLoss { .. } => Self::Other,
        }
    }

    /// A summary call refused before it ran. A summary the full adapter kept
    /// waiting past its bound is named retryable, never a permanent failure.
    pub fn of_refusal(refusal: &grapt_runtime::SummaryRefusal) -> Option<Self> {
        refusal.is_saturated().then_some(Self::Transient)
    }

    pub fn public(self) -> grapt_session::execution::CompactionRecovery {
        use grapt_session::execution::CompactionRecovery as Public;
        match self {
            Self::Context => Public::Context,
            Self::Authentication => Public::Authentication,
            Self::Quota => Public::Quota,
            Self::UsageLimit { reset } => Public::UsageLimit { reset },
            Self::Transient => Public::Transient,
            Self::Other => Public::Other,
            Self::NoProgress => Public::NoProgress,
            Self::DidNotFit => Public::DidNotFit,
            Self::PayloadDidNotFit => Public::PayloadDidNotFit,
            Self::Unfittable => Public::Unfittable,
        }
    }

    pub fn message(self) -> String {
        self.public().message()
    }

    fn trims(self) -> bool {
        matches!(
            self,
            Self::NoProgress | Self::DidNotFit | Self::PayloadDidNotFit | Self::Unfittable
        )
    }

    /// Whether a provider compaction that failed so leaves Grapt's own summary
    /// no better chance. A request refused for its size does not: a gateway's
    /// body limit can sit below the advertised window, and Grapt's summary
    /// request can be made smaller than the one refused.
    pub fn blocks_fallback(self) -> bool {
        matches!(
            self,
            Self::Authentication | Self::Quota | Self::UsageLimit { .. } | Self::Other
        )
    }
}

/// The last failure a Session's compaction ended in, and the input it failed
/// on: `None` when the runtime, not this compactor, decided it.
#[derive(Clone)]
struct Last {
    reported: bool,
    cause: Cause,
    input: Option<MessageId>,
}

/// Process-memory observations, not a retry worker or durable authority:
/// nothing here stops a compaction. Forgetting a Session at capacity costs at
/// most one untrimmed retry and the generic failure message.
#[derive(Clone, Default)]
pub struct Registry(Arc<Mutex<BTreeMap<SessionId, Last>>>, BodyLimits);

/// The smallest request body each Session's serving target refused for its
/// size, which can sit below the advertised window. A trimmed retry fits
/// both. A limit belongs to the route and model that enforced it: another
/// target, or a larger request that later succeeds on the same one, owes it
/// nothing. What a Session learned is carried through its durable log, so a
/// restarted process trims toward it instead of starting over.
#[derive(Clone, Default)]
struct BodyLimits(Arc<Mutex<BTreeMap<SessionId, SessionBodies>>>);

/// One Session's body limits. A Session is forgotten whole, its bounds with
/// its durable record, so what remains is never written over a log that
/// holds more.
#[derive(Default)]
struct SessionBodies {
    bounds: BTreeMap<BodyTarget, BodyBound>,
    /// The largest encoded body each target answered in this process, so the
    /// first refusal trims toward a known-good size instead of a floor.
    accepted: BTreeMap<BodyTarget, u64>,
    /// The limits its log holds, as this entry read or last wrote them.
    /// `None` until read: an entry made before then, or after the Session
    /// was forgotten, knows nothing of the log and never overwrites it. A
    /// bound an answer cleared is gone from `bounds` while the log still
    /// holds it, which the next write records.
    durable: Option<Vec<grapt_session::notice::BodyLimit>>,
    /// The target and body of an overflow refusal that named no bound,
    /// until the target answers or refuses again ([`Session::overflow_unexplained`]).
    unexplained: Option<(BodyTarget, u64)>,
}

/// `session`'s entry, forgetting the first other Session whole at capacity.
fn bodies<'a>(
    sessions: &'a mut BTreeMap<SessionId, SessionBodies>,
    session: &SessionId,
) -> &'a mut SessionBodies {
    if !sessions.contains_key(session) && sessions.len() >= MAX_SESSIONS {
        sessions.pop_first();
    }
    sessions.entry(session.clone()).or_default()
}

/// What one target showed of its body limit: the smallest body it refused,
/// the largest smaller one it then answered, and whether it answered since
/// it last refused.
#[derive(Clone, Copy, Debug)]
struct BodyBound {
    refused: u64,
    accepted: Option<u64>,
    settled: bool,
}

impl BodyBound {
    /// The body a request is trimmed below. Straight after a refusal, the
    /// largest body answered since, or the smallest projection where none
    /// was: the limit lies somewhere below the refused body, and only those
    /// are known to pass. Once one passes, halfway between it and the refused
    /// body, so later requests regain what the limit allows instead of
    /// staying at the body that first passed.
    fn target(self) -> u64 {
        match (self.settled, self.accepted) {
            (true, Some(accepted)) => accepted
                .saturating_add(1)
                .saturating_add(self.refused.saturating_sub(accepted).saturating_sub(1) / 2),
            (_, accepted) => accepted.map_or(1, |accepted| accepted.saturating_add(1)),
        }
    }
}

/// The serving target a body limit was observed on: the route, provider and
/// model a request was sent to, as a digest stable across processes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct BodyTarget(String);

impl BodyTarget {
    pub fn new(route: &str, provider: &str, model: &str) -> Self {
        Self(grapt_store::event::canonical::canonical_hash_hex(
            &serde_json::json!(["body-limit", route, provider, model]),
        ))
    }

    pub fn of(target: &grapt_types::ResolvedModelTarget) -> Self {
        let model = target.model_ref();
        Self::new(
            target.route().as_str(),
            model.provider().as_str(),
            model.model().as_str(),
        )
    }

    pub fn calibration_target(&self) -> Option<grapt_session::notice::CalibrationTarget> {
        grapt_session::notice::CalibrationTarget::new(self.0.clone())
    }
}

impl Registry {
    /// Consume only a failure the current execution's compactor reported.
    /// Optional threshold checks do not report a failure.
    pub fn take_failure(&self, session: &SessionId) -> Option<Cause> {
        let mut sessions = lock(&self.0);
        let previous = sessions.get_mut(session)?;
        let reported = std::mem::take(&mut previous.reported);
        reported.then_some(previous.cause)
    }

    /// Seed `session`'s body limits from its durable log, once per process
    /// and never over one it already holds. `read` failing starts without
    /// them, and nothing is written over that log until a read succeeds.
    pub fn restore_body_limits<E>(
        &self,
        session: &SessionId,
        read: impl FnOnce() -> Result<Vec<grapt_session::notice::BodyLimit>, E>,
    ) -> Result<(), E> {
        if (lock(&self.1 .0).get(session)).is_some_and(|entry| entry.durable.is_some()) {
            return Ok(());
        }
        let limits = read()?;
        let mut sessions = lock(&self.1 .0);
        let entry = bodies(&mut sessions, session);
        for limit in &limits {
            let target = BodyTarget(limit.target.as_str().to_owned());
            entry.bounds.entry(target).or_insert(BodyBound {
                refused: limit.refused,
                accepted: limit.accepted,
                settled: limit.settled,
            });
        }
        entry.durable = Some(limits);
        Ok(())
    }

    /// Record `session`'s body limits through `write` when they changed
    /// since its log last held them, a bound an answer cleared included. A
    /// Session whose log this process never read, or has forgotten since,
    /// writes nothing. A failed write is retried next time.
    pub fn persist_body_limits<E>(
        &self,
        session: &SessionId,
        write: impl FnOnce(&[grapt_session::notice::BodyLimit]) -> Result<(), E>,
    ) -> Result<(), E> {
        let limits: Vec<_> = {
            let sessions = lock(&self.1 .0);
            // Never read, or forgotten since: nothing here describes the log.
            let Some((entry, Some(written))) =
                sessions.get(session).map(|entry| (entry, &entry.durable))
            else {
                return Ok(());
            };
            let limits = (entry.bounds.iter())
                .filter_map(|(target, bound)| {
                    Some(grapt_session::notice::BodyLimit {
                        target: grapt_session::notice::CalibrationTarget::new(target.0.clone())?,
                        refused: bound.refused,
                        accepted: bound.accepted,
                        settled: bound.settled,
                    })
                })
                .take(grapt_session::notice::MAX_BODY_LIMITS)
                .collect();
            if &limits == written {
                return Ok(());
            }
            limits
        };
        write(&limits)?;
        if let Some(entry) = lock(&self.1 .0).get_mut(session) {
            entry.durable = Some(limits);
        }
        Ok(())
    }

    /// The Step ended because the context a compaction left still did not
    /// fit, decided after the compaction itself succeeded (a provider-native
    /// or structural one). It is named as did-not-fit, and the next input
    /// runs trimmed, exactly as when the compactor's own guard decides it.
    pub fn did_not_fit(&self, session: &SessionId) -> Cause {
        insert(
            &mut lock(&self.0),
            session,
            Last {
                reported: false,
                cause: Cause::DidNotFit,
                input: None,
            },
        );
        Cause::DidNotFit
    }

    /// Same as [`Self::did_not_fit`], when the post-compaction refusal was a
    /// structural request payload limit (text or image bytes) rather than the
    /// model's token context window.
    pub fn payload_did_not_fit(&self, session: &SessionId) -> Cause {
        insert(
            &mut lock(&self.0),
            session,
            Last {
                reported: false,
                cause: Cause::PayloadDidNotFit,
                input: None,
            },
        );
        Cause::PayloadDidNotFit
    }
}

fn insert(sessions: &mut BTreeMap<SessionId, Last>, session: &SessionId, last: Last) {
    if !sessions.contains_key(session) && sessions.len() >= MAX_SESSIONS {
        sessions.pop_first();
    }
    sessions.insert(session.clone(), last);
}

impl std::fmt::Debug for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CompactionRecovery([REDACTED])")
    }
}

#[derive(Clone)]
pub struct Session {
    registry: Registry,
    session: SessionId,
    input: MessageId,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CompactionRecoverySession([REDACTED])")
    }
}

impl Session {
    pub fn new(registry: Registry, session: SessionId, input: MessageId) -> Self {
        Self {
            registry,
            session,
            input,
        }
    }

    pub fn promote_input(&mut self, input: &MessageId) {
        self.input = input.clone();
    }

    /// A compaction that left no usable context ended the last input; a new
    /// input runs on a visibly trimmed context instead of the same summary.
    pub fn trim_requested(&self) -> bool {
        lock(&self.registry.0)
            .get(&self.session)
            .is_some_and(|previous| {
                previous.cause.trims() && previous.input.as_ref() != Some(&self.input)
            })
    }

    pub fn failed(&self, cause: Cause) {
        insert(
            &mut lock(&self.registry.0),
            &self.session,
            Last {
                reported: false,
                cause,
                input: Some(self.input.clone()),
            },
        );
    }

    pub fn report_failure(&self) {
        if let Some(previous) = lock(&self.registry.0).get_mut(&self.session) {
            previous.reported = true;
        }
    }

    pub fn succeeded(&self) {
        lock(&self.registry.0).remove(&self.session);
    }

    /// A request of `bytes` encoded body bytes was refused for its size by
    /// `target`.
    pub fn body_refused(&self, target: &BodyTarget, bytes: u64) {
        let mut sessions = lock(&self.registry.1 .0);
        let entry = bodies(&mut sessions, &self.session);
        if entry
            .accepted
            .get(target)
            .is_some_and(|accepted| *accepted >= bytes)
        {
            entry.accepted.remove(target);
        }
        let prior_accepted = entry
            .accepted
            .get(target)
            .copied()
            .filter(|accepted| *accepted < bytes);
        let limits = &mut entry.bounds;
        if let Some(bound) = limits.get_mut(target) {
            bound.refused = bound.refused.min(bytes);
            bound.settled = false;
            // An answer at or past a body now refused no longer bounds it.
            bound.accepted = bound.accepted.filter(|accepted| *accepted < bound.refused);
            return;
        }
        if limits.len() >= grapt_session::notice::MAX_BODY_LIMITS {
            limits.pop_first();
        }
        limits.insert(
            target.clone(),
            BodyBound {
                refused: bytes,
                accepted: prior_accepted,
                settled: false,
            },
        );
    }

    /// `target` refused a request of `bytes` as an overflow that names no
    /// bound: no body-size code, and no count that shows the request fit its
    /// window. Once is remembered; a second before `target` answers is taken
    /// for a body limit, provisionally, at the smaller of the two bodies, so
    /// repeated unexplained overflows still trim the next request. Each
    /// answer then refines that bound ([`Self::body_accepted`]).
    pub fn overflow_unexplained(&self, target: &BodyTarget, bytes: u64) {
        let mut sessions = lock(&self.registry.1 .0);
        let entry = bodies(&mut sessions, &self.session);
        match entry.unexplained.take() {
            Some((previous, first)) if previous == *target => {
                drop(sessions);
                self.body_refused(target, first.min(bytes));
            }
            _ => entry.unexplained = Some((target.clone(), bytes)),
        }
    }

    /// A request of `bytes` encoded body bytes succeeded on `target`: a
    /// refusal at or below that size no longer describes it; a smaller body
    /// is one the limit admits. Either way an earlier unexplained overflow
    /// there no longer repeats, and the largest answered body is remembered
    /// so a later first refusal trims toward a known-good size.
    pub fn body_accepted(&self, target: &BodyTarget, bytes: u64) {
        let mut sessions = lock(&self.registry.1 .0);
        let entry = bodies(&mut sessions, &self.session);
        if !entry.accepted.contains_key(target)
            && entry.accepted.len() >= grapt_session::notice::MAX_BODY_LIMITS
        {
            entry.accepted.pop_first();
        }
        entry
            .accepted
            .entry(target.clone())
            .and_modify(|largest| *largest = (*largest).max(bytes))
            .or_insert(bytes);
        if entry
            .unexplained
            .as_ref()
            .is_some_and(|(at, _)| at == target)
        {
            entry.unexplained = None;
        }
        let Some(bound) = entry.bounds.get_mut(target) else {
            return;
        };
        if bytes >= bound.refused {
            entry.bounds.remove(target);
            return;
        }
        bound.accepted = Some(bound.accepted.map_or(bytes, |accepted| accepted.max(bytes)));
        bound.settled = true;
    }

    fn bound(&self, target: &BodyTarget) -> Option<BodyBound> {
        let sessions = lock(&self.registry.1 .0);
        let bound = sessions.get(&self.session)?.bounds.get(target).copied();
        bound
    }

    /// The smallest body `target` refused this Session for its size.
    pub fn body_limit(&self, target: &BodyTarget) -> Option<u64> {
        self.bound(target).map(|bound| bound.refused)
    }

    /// The body a request to `target` is trimmed below while it holds a
    /// body limit ([`BodyBound::target`]), never above that limit.
    pub fn body_target(&self, target: &BodyTarget) -> Option<u64> {
        self.bound(target)
            .map(|bound| bound.target().min(bound.refused))
    }
}

/// Provider-compaction fallback diagnostics from closed failure classes.
pub fn fallback_reason(reason: &grapt_types::AttemptTerminalReason) -> &'static str {
    use grapt_types::{AttemptTerminalReason, ProviderFailureClass};
    match reason {
        AttemptTerminalReason::ProviderFailure { class } => match class {
            ProviderFailureClass::Transport => "interrupted",
            ProviderFailureClass::NoProgressTimeout => "no-progress-timeout",
            ProviderFailureClass::InvalidProviderOutput => "malformed",
            ProviderFailureClass::RateLimit
            | ProviderFailureClass::ProviderInternal
            | ProviderFailureClass::Authentication
            | ProviderFailureClass::Quota
            | ProviderFailureClass::ContentPolicy
            | ProviderFailureClass::InvalidRequest
            | ProviderFailureClass::UnknownProvider
            | ProviderFailureClass::NoRoute
            | ProviderFailureClass::LocalRefusal => "refused",
        },
        AttemptTerminalReason::Interrupted { .. } => "interrupted",
        _ => "refused",
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|_| panic!("compaction recovery lock poisoned"))
}

#[cfg(test)]
mod tests;
