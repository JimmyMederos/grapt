//! An approver is an authenticated live subscription, never a durable grant.
use super::*;
use grapt_types::{LocationRef, MessageId, PermissionId, SessionId, TurnOwner};

pub(super) const APPROVER_HEADER: &str = "x-grapt-approver";
/// The pre-rename spelling, still accepted from external approver clients.
pub(super) const LEGACY_APPROVER_HEADER: &str = "x-secode-approver"; // grapt-rename: keep
/// Optional prompt input identity that scopes an approver to its own turn.
pub(super) const APPROVER_INPUT_HEADER: &str = "x-grapt-approver-input";
/// How an approver takes the questions of a turn it approves for. Its one value,
/// `wait`, is a client's that settles each while the turn is still running and
/// follows nothing after its end, so no question may outlive its call.
pub(super) const APPROVER_QUESTIONS_HEADER: &str = "x-grapt-approver-questions";
/// The one Session whose woken turns an approver takes: those the service
/// started for a background result, which nobody prompted. Alone it approves
/// for no other turn; beside [`APPROVER_INPUT_HEADER`], for that input's too.
/// A name of its own, so no reader takes it for approval of a whole Session.
pub(super) const APPROVER_WOKEN_HEADER: &str = "x-grapt-approver-woken";

/// The only value of header `name`, if it was sent; one sent twice is refused.
fn single<'a>(headers: &'a hyper::HeaderMap, name: &str) -> Result<Option<&'a str>, ()> {
    let mut values = headers.get_all(name).iter();
    match (values.next(), values.next()) {
        (value, None) => value
            .map(|value| value.to_str().map_err(|_| ()))
            .transpose(),
        (_, Some(_)) => Err(()),
    }
}

#[derive(Debug, Clone)]
pub(super) struct Approver {
    principal: SealedPrincipal,
    session: Option<SessionId>,
    input: Option<MessageId>,
    woken: bool,
    automated: bool,
    questions_wait: bool,
}

impl Approver {
    pub(super) fn from_request(request: &Request<Body>) -> Result<Option<Self>, ()> {
        let headers = request.headers();
        // Both spellings may be sent only when each appears once and they agree.
        let mut session = None;
        for name in [APPROVER_HEADER, LEGACY_APPROVER_HEADER] {
            let Some(value) = single(headers, name)? else {
                continue;
            };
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
        let input: Option<MessageId> = match single(headers, APPROVER_INPUT_HEADER)? {
            // Only an approver of one Session may name one of its inputs.
            Some(_) if !matches!(session, Some(Some(_))) => return Err(()),
            Some(value) => Some(value.parse().map_err(|_| ())?),
            None => None,
        };
        let woken: Option<SessionId> = match single(headers, APPROVER_WOKEN_HEADER)? {
            Some(value) => Some(value.parse().map_err(|_| ())?),
            None => None,
        };
        // It narrows an approver to turns of its Session, never widens one.
        let session = match (session, &woken) {
            (None, Some(woken)) => Some(Some(woken.clone())),
            (Some(session), Some(woken)) if input.is_none() || session.as_ref() != Some(woken) => {
                return Err(())
            }
            (session, _) => session,
        };
        let questions_wait = match single(headers, APPROVER_QUESTIONS_HEADER)? {
            None => false,
            Some("wait") => true,
            Some(_) => return Err(()),
        };
        let Some(session) = session else {
            return if questions_wait { Err(()) } else { Ok(None) };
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
            woken: woken.is_some(),
            automated,
            questions_wait,
        }))
    }

    fn matches(&self, principal: &SealedPrincipal, session: &SessionId, owner: &TurnOwner) -> bool {
        self.principal.principal() == principal.principal()
            && self.session.as_ref().is_none_or(|id| id == session)
            && (!self.turn_scoped()
                || (self.woken && owner.woken)
                || (self.input.is_some() && self.input == owner.input))
    }

    /// Whether it approves for some of its Session's turns alone. Such an
    /// approver presents no form a turn does not wait for.
    fn turn_scoped(&self) -> bool {
        self.input.is_some() || self.woken
    }
}

/// One observation of continuous approver presence, latched on the first gap.
#[derive(Debug)]
pub(super) struct ApprovalState {
    principal: SealedPrincipal,
    session: SessionId,
    permission: PermissionId,
    owner: TurnOwner,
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
            &self.owner,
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
    owner: &'a TurnOwner,
    location: &'a LocationRef,
) -> impl Iterator<Item = &'a Approver> {
    subscribers.iter().filter_map(move |subscriber| {
        subscriber.approver.as_ref().filter(|approver| {
            approver.matches(principal, session, owner)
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
            presented == Some(session) && !approver.turn_scoped() && !approver.automated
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
        owner: impl Into<TurnOwner>,
        location: LocationRef,
    ) -> Result<ApprovalWatch, SseError> {
        self.watch_approval_recipients(
            principal,
            session,
            permission,
            owner.into(),
            location,
            false,
        )
    }

    pub fn watch_interactive_approvals(
        self: &Arc<Self>,
        principal: &SealedPrincipal,
        session: &SessionId,
        permission: &PermissionId,
        owner: impl Into<TurnOwner>,
        location: LocationRef,
    ) -> Result<ApprovalWatch, SseError> {
        self.watch_approval_recipients(principal, session, permission, owner.into(), location, true)
    }

    fn watch_approval_recipients(
        self: &Arc<Self>,
        principal: &SealedPrincipal,
        session: &SessionId,
        permission: &PermissionId,
        owner: TurnOwner,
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
            owner,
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
