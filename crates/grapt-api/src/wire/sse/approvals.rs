//! An approver is an authenticated live subscription, never a durable grant.
use super::*;
use grapt_types::{LocationRef, MessageId, PermissionId, SessionId};

pub(super) const APPROVER_HEADER: &str = "x-grapt-approver";
/// The pre-rename spelling, still accepted from external approver clients.
pub(super) const LEGACY_APPROVER_HEADER: &str = "x-secode-approver"; // grapt-rename: keep
/// Optional prompt input identity that scopes an approver to its own turn.
pub(super) const APPROVER_INPUT_HEADER: &str = "x-grapt-approver-input";
/// How an approver takes the questions of a turn it approves for. Its one value,
/// `wait`, is a client's that settles each while the turn is still running and
/// follows nothing after its end, so no question may outlive its call.
pub(super) const APPROVER_QUESTIONS_HEADER: &str = "x-grapt-approver-questions";

#[derive(Debug, Clone)]
pub(super) struct Approver {
    principal: SealedPrincipal,
    session: Option<SessionId>,
    input: Option<MessageId>,
    automated: bool,
    questions_wait: bool,
}

impl Approver {
    pub(super) fn from_request(request: &Request<Body>) -> Result<Option<Self>, ()> {
        let headers = request.headers();
        // Both spellings may be sent only when each appears once and they agree.
        let mut session = None;
        for name in [APPROVER_HEADER, LEGACY_APPROVER_HEADER] {
            let mut values = headers.get_all(name).iter();
            let first = values.next();
            if values.next().is_some() {
                return Err(());
            }
            let Some(value) = first else {
                continue;
            };
            let value = value.to_str().map_err(|_| ())?;
            let parsed = if value == "*" {
                None
            } else {
                Some(value.parse().map_err(|_| ())?)
            };
            match &session {
                Some(earlier) if *earlier != parsed => return Err(()),
                Some(_) => {}
                None => session = Some(parsed),
            }
        }
        let mut input_values = headers.get_all(APPROVER_INPUT_HEADER).iter();
        let first_input = input_values.next();
        if input_values.next().is_some() {
            return Err(());
        }
        let mut questions = headers.get_all(APPROVER_QUESTIONS_HEADER).iter();
        let questions_wait = match (questions.next(), questions.next()) {
            (None, _) => false,
            (Some(value), None) if value == "wait" => true,
            (Some(_), _) => return Err(()),
        };
        let Some(session) = session else {
            return if first_input.is_some() || questions_wait {
                Err(())
            } else {
                Ok(None)
            };
        };
        let input = match first_input {
            None => None,
            Some(_) if session.is_none() => return Err(()),
            Some(value) => Some(value.to_str().map_err(|_| ())?.parse().map_err(|_| ())?),
        };
        let principal = request
            .extensions()
            .get::<SealedPrincipal>()
            .cloned()
            .ok_or(())?;
        let automated = headers
            .get("x-grapt-approver-mode")
            .is_some_and(|value| value == "automatic");
        Ok(Some(Self {
            principal,
            session,
            input,
            automated,
            questions_wait,
        }))
    }

    fn matches(
        &self,
        principal: &SealedPrincipal,
        session: &SessionId,
        owner_input: Option<&MessageId>,
    ) -> bool {
        self.principal.principal() == principal.principal()
            && self.session.as_ref().is_none_or(|id| id == session)
            && self.input.as_ref().is_none_or(|id| owner_input == Some(id))
    }
}

/// One observation of continuous approver presence, latched on the first gap.
#[derive(Debug)]
pub(super) struct ApprovalState {
    principal: SealedPrincipal,
    session: SessionId,
    permission: PermissionId,
    owner_input: Option<MessageId>,
    location: LocationRef,
    interactive_only: bool,
    available: AtomicBool,
}

impl ApprovalState {
    fn approvers<'a>(
        &'a self,
        subscribers: &'a [SubscriberSender],
    ) -> impl Iterator<Item = &'a Approver> {
        live_approvers(
            subscribers,
            &self.principal,
            &self.session,
            self.owner_input.as_ref(),
            &self.location,
        )
    }

    fn matches(&self, subscribers: &[SubscriberSender]) -> bool {
        self.approvers(subscribers)
            .any(|approver| !self.interactive_only || !approver.automated)
    }
}

fn live_approvers<'a>(
    subscribers: &'a [SubscriberSender],
    principal: &'a SealedPrincipal,
    session: &'a SessionId,
    owner_input: Option<&'a MessageId>,
    location: &'a LocationRef,
) -> impl Iterator<Item = &'a Approver> {
    subscribers.iter().filter_map(move |subscriber| {
        subscriber.approver.as_ref().filter(|approver| {
            approver.matches(principal, session, owner_input)
                && !subscriber.sink.is_closed()
                && !subscriber.sink.is_invalidated()
                && interested(&subscriber.interest, Some(location))
        })
    })
}

/// Subscriber membership and pending presence observations share one lock.
/// The observations issue no authority and own no permission decisions.
#[derive(Debug)]
pub(super) struct SubscriberRegistry {
    senders: Vec<SubscriberSender>,
    observations: Vec<std::sync::Weak<ApprovalState>>,
    /// The hub's stream positions, advanced only under this lock.
    pub(super) positions: crate::event_stream::positions::StreamPositions,
    /// Every positioned frame offered, for resumes; under the same lock.
    pub(super) replay: crate::event_stream::replay::ReplayRing,
}

impl SubscriberRegistry {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            senders: Vec::with_capacity(capacity),
            observations: Vec::new(),
            positions: crate::event_stream::positions::StreamPositions::new(),
            replay: crate::event_stream::replay::ReplayRing::default(),
        }
    }

    pub(super) fn refresh(&mut self) {
        let senders = &self.senders;
        self.observations.retain(|weak| {
            let Some(state) = weak.upgrade() else {
                return false;
            };
            if !state.matches(senders) {
                state.available.store(false, Ordering::Release);
            }
            true
        });
    }
}

impl std::ops::Deref for SubscriberRegistry {
    type Target = Vec<SubscriberSender>;
    fn deref(&self) -> &Self::Target {
        &self.senders
    }
}
impl std::ops::DerefMut for SubscriberRegistry {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.senders
    }
}

#[derive(Debug)]
pub(super) struct ApprovalDrop {
    pub(super) subscribers: Arc<Mutex<SubscriberRegistry>>,
    pub(super) changes: Arc<tokio::sync::watch::Sender<()>>,
}

/// Watches the same bounded subscriber owner that delivers permission notices.
#[derive(Debug, Clone)]
pub struct ApprovalWatch {
    hub: Arc<DogfoodEventHub>,
    state: Arc<ApprovalState>,
    changed: tokio::sync::watch::Receiver<()>,
}

impl ApprovalWatch {
    pub fn available(&self) -> Result<bool, SseError> {
        let _registry = self
            .hub
            .subscribers
            .lock()
            .map_err(|_| SseError::RegistryUnavailable)?;
        Ok(self.state.available.load(Ordering::Acquire))
    }

    /// Whether an approver of this turn needs its questions settled within it.
    pub fn questions_wait(&self) -> Result<bool, SseError> {
        let registry = self
            .hub
            .subscribers
            .lock()
            .map_err(|_| SseError::RegistryUnavailable)?;
        let waits = self
            .state
            .approvers(&registry)
            .any(|approver| approver.questions_wait);
        Ok(waits)
    }

    /// A fast reconnect cannot erase a last-approver disconnect before the
    /// permission owner gets polled. A new call takes a fresh observation.
    pub async fn unavailable(&mut self) -> Result<(), SseError> {
        loop {
            if !self.available()? {
                return Ok(());
            }
            self.changed
                .changed()
                .await
                .map_err(|_| SseError::RegistryUnavailable)?;
        }
    }
}

/// Whether a subscriber is one of `session`'s own windows: it approves for that
/// Session alone, or it shows it.
pub(super) fn shows(
    session: &SessionId,
    approver: Option<&Approver>,
    shown: Option<&SessionId>,
) -> bool {
    let approves = approver.and_then(|approver| approver.session.as_ref());
    approves == Some(session) || shown == Some(session)
}

impl DogfoodEventHub {
    /// A global form needs a live, explicitly authenticated location-wide UI.
    /// This is availability, not an answer grant; global-form routes still
    /// authenticate and validate their real location at settlement.
    pub fn has_global_form_recipient(&self, location: &LocationRef) -> Result<bool, SseError> {
        self.has_recipient(location, |_, approver| approver.session.is_none())
    }

    /// A form a server asks of one Session needs a live UI for that Session: an
    /// approver of it, or a location-wide UI now showing it. An approver of one
    /// turn's permissions presents no forms, and neither does an automatic one.
    pub fn has_session_form_recipient(
        &self,
        location: &LocationRef,
        session: &SessionId,
    ) -> Result<bool, SseError> {
        self.has_recipient(location, |subscriber, approver| {
            let presented = approver.session.as_ref().or(subscriber.shown.as_ref());
            presented == Some(session) && approver.input.is_none() && !approver.automated
        })
    }

    fn has_recipient(
        &self,
        location: &LocationRef,
        presents: impl Fn(&SubscriberSender, &Approver) -> bool,
    ) -> Result<bool, SseError> {
        let registry = self
            .subscribers
            .lock()
            .map_err(|_| SseError::RegistryUnavailable)?;
        Ok(registry.iter().any(|subscriber| {
            subscriber
                .approver
                .as_ref()
                .is_some_and(|approver| presents(subscriber, approver))
                && !subscriber.sink.is_closed()
                && !subscriber.sink.is_invalidated()
                && interested(&subscriber.interest, Some(location))
        }))
    }

    pub fn watch_approvals(
        self: &Arc<Self>,
        principal: &SealedPrincipal,
        session: &SessionId,
        permission: &PermissionId,
        owner_input: Option<MessageId>,
        location: LocationRef,
    ) -> Result<ApprovalWatch, SseError> {
        self.watch_approval_recipients(principal, session, permission, owner_input, location, false)
    }

    pub fn watch_interactive_approvals(
        self: &Arc<Self>,
        principal: &SealedPrincipal,
        session: &SessionId,
        permission: &PermissionId,
        owner_input: Option<MessageId>,
        location: LocationRef,
    ) -> Result<ApprovalWatch, SseError> {
        self.watch_approval_recipients(principal, session, permission, owner_input, location, true)
    }

    fn watch_approval_recipients(
        self: &Arc<Self>,
        principal: &SealedPrincipal,
        session: &SessionId,
        permission: &PermissionId,
        owner_input: Option<MessageId>,
        location: LocationRef,
        interactive_only: bool,
    ) -> Result<ApprovalWatch, SseError> {
        let mut registry = self
            .subscribers
            .lock()
            .map_err(|_| SseError::RegistryUnavailable)?;
        registry.refresh();
        if registry.observations.len() >= MAX_SSE_SUBSCRIBERS {
            return Err(SseError::ApprovalWatchBound);
        }
        let state = Arc::new(ApprovalState {
            principal: principal.clone(),
            session: session.clone(),
            permission: permission.clone(),
            owner_input,
            location,
            interactive_only,
            available: AtomicBool::new(true),
        });
        state
            .available
            .store(state.matches(&registry), Ordering::Release);
        registry.observations.push(Arc::downgrade(&state));
        Ok(ApprovalWatch {
            hub: Arc::clone(self),
            state,
            changed: self.approval_changes.subscribe(),
        })
    }

    /// The caller holds the permission owner while this lock fences the
    /// synchronous durable decision against last-approver disconnect. None
    /// denotes an HTTP-only request with no pending tool observation.
    pub fn with_permission_approval<R>(
        &self,
        principal: &SealedPrincipal,
        session: &SessionId,
        permission: &PermissionId,
        decide: impl FnOnce(Option<bool>) -> R,
    ) -> Result<R, SseError> {
        let mut registry = self
            .subscribers
            .lock()
            .map_err(|_| SseError::RegistryUnavailable)?;
        registry.refresh();
        let mut available = None;
        for state in registry
            .observations
            .iter()
            .filter_map(std::sync::Weak::upgrade)
        {
            let owner = state.principal.principal();
            let caller = principal.principal();
            if state.permission == *permission
                && state.session == *session
                && owner.receipt().subject() == caller.receipt().subject()
                && owner.client() == caller.client()
            {
                let present = state.available.load(Ordering::Acquire);
                available = Some(available.unwrap_or(true) && present);
            }
        }
        Ok(decide(available))
    }

    pub(super) fn approvals_changed(&self) {
        self.approval_changes.send_replace(());
    }
}

#[cfg(test)]
mod tests;
