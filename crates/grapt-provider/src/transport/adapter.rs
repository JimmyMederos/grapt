//! The one provider adapter: stage an attempt for any route family, send it
//! once, and hand back a stream.
//!
//! A shared capacity registry enforces exactly one provider
//! `stream(request)` call per physical attempt across all families.
//!
//! # What differs per family, and what does not
//!
//! Differs: the URL path, the headers, the request body, and the decoder. All
//! four are settled by [`crate::request::ProtocolFamily`] before a socket
//! exists, and all four live in [`crate::routes`].
//!
//! Does not differ: TLS construction, the two injected deadlines, redirect and
//! proxy refusal, account-scoped connection reuse, the capacity slot and its `Drop`
//! release, the zero-byte staging window, and the single point at which bytes
//! leave. Those properties have one shared implementation to check.
//!
//! # Zero bytes before the first poll
//!
//! [`ProviderAdapter::stage`] is synchronous and touches no socket. A runtime
//! that must make the attempt durable BEFORE the provider opens therefore has a
//! guaranteed window, and [`StagedAttempt::send`] is the single line in this
//! crate at which bytes leave the process for an attempt.

use std::collections::VecDeque;
use std::time::Duration;

use std::sync::Mutex;

use grapt_types::{AccountId, CredentialVersion, ModelId, SessionId};

use crate::codex::{CodexDeadlines, CodexError};
use crate::credential::CredentialLease;
use crate::fragment::AttemptFragment;
use crate::replay::ReplayCoordinates;
use crate::request::ProviderRequest;
use crate::route::ProviderEndpoint;
use crate::transport::capture::CaptureExchange;
use crate::transport::client_pool::{ClientFactory, PooledClient, ScopedClients};
use crate::transport::slot::{ActiveAttempts, AttemptSlot};
use crate::transport::stream::{ProviderStream, RouteDecoder};

mod chronology;
mod routing;
mod send;
use routing::{decoder_for, request_url, verify_scope};

/// Everything one attempt needs, for any family.
#[allow(
    missing_debug_implementations,
    reason = "it owns a CredentialLease; a derived formatter would print the request and reach the lease"
)]
pub struct AttemptInput {
    pub(crate) attempt: grapt_types::PhysicalAttemptId,
    pub(crate) endpoint: ProviderEndpoint,
    pub(crate) lease: CredentialLease,
    pub(crate) request: ProviderRequest,
    pub(crate) user_agent: String,
}

impl AttemptInput {
    pub fn attempt(&self) -> &grapt_types::PhysicalAttemptId {
        &self.attempt
    }

    pub(crate) fn replay_coordinates(&self) -> ReplayCoordinates<'_> {
        ReplayCoordinates {
            family: self.request.family(),
            endpoint: &self.endpoint,
            account: self.lease.account(),
            credential: self.lease.credential_version(),
        }
    }

    pub(crate) fn drop_unreplayable_reasoning(&mut self) {
        let coordinates = ReplayCoordinates {
            family: self.request.family(),
            endpoint: &self.endpoint,
            account: self.lease.account(),
            credential: self.lease.credential_version(),
        };
        crate::replay_filter::drop_unreplayable_reasoning(&mut self.request, &coordinates);
    }

    fn prepare_replays(&mut self) -> Result<(), CodexError> {
        self.drop_unreplayable_reasoning();
        crate::replay_filter::refuse_unbound_compaction(&self.request, &self.replay_coordinates())
            .map_err(|reason| CodexError::RequestBuild {
                reason: reason.to_owned(),
            })
    }
}

/// What opening one attempt produced.
#[derive(Debug)]
pub enum ProviderOpen {
    /// A live stream. The caller drives it to a terminal fragment.
    ///
    /// Boxed: a live stream owns the response, the SSE buffer and the route
    /// decoder, so an unboxed variant would make every pre-stream FAILURE carry
    /// a streaming-sized value.
    Streaming(Box<ProviderStream>),
    /// The attempt failed before any fragment could be produced. The payload is
    /// always an [`AttemptFragment::ProviderFailure`], so a pre-stream failure
    /// travels through the same vocabulary — and therefore the same retry
    /// classification — as a mid-stream one.
    Failed(Box<AttemptFragment>),
    /// A volatile local diagnostic beside a failure, never inside its fragment.
    FailedWithDetail {
        fragment: Box<AttemptFragment>,
        detail: crate::ProviderErrorDetail,
    },
}

/// Session affinity is local to this opener's verified route and credential.
#[derive(Default)]
struct SessionRouting(Box<Mutex<VecDeque<(RoutingScope, crate::CodexTurn)>>>);

#[derive(PartialEq, Eq)]
struct RoutingScope {
    session: SessionId,
    account: AccountId,
    credential: CredentialVersion,
    endpoint: ProviderEndpoint,
}

impl SessionRouting {
    fn for_session(
        &self,
        session: &SessionId,
        lease: &CredentialLease,
        endpoint: &ProviderEndpoint,
    ) -> Option<crate::CodexTurn> {
        const MAX_SESSIONS: usize = 512;
        let scope = RoutingScope {
            session: session.clone(),
            account: lease.account().clone(),
            credential: lease.credential_version().clone(),
            endpoint: endpoint.clone(),
        };
        // Staging does not block the runtime to acquire a performance hint.
        let mut held = self.0.try_lock().ok()?;
        let previous = held.iter().position(|(key, _)| key == &scope);
        let turn = previous
            .and_then(|index| held.remove(index))
            .map(|(_, turn)| turn)
            .unwrap_or_default();
        if held.len() == MAX_SESSIONS {
            held.pop_front();
        }
        held.push_back((scope, turn.clone()));
        Some(turn)
    }

    fn clear_session(&self, session: &SessionId) {
        if let Ok(mut held) = self.0.lock() {
            held.retain(|(key, turn)| {
                if &key.session == session {
                    turn.clear_sync();
                    false
                } else {
                    true
                }
            });
        }
    }
}

/// The provider adapter. One lazy transport pool per account and route origin;
/// credentials are checked and placed independently for every attempt.
pub struct ProviderAdapter {
    clients: ScopedClients,
    compatible_protocol: crate::CompatibleProtocol,
    service_tier: Option<crate::ServiceTier>,
    session_routing: SessionRouting,
    // Hints select where to checkpoint, never what to compare. A missed
    // stage or an eviction cannot certify a different-length prefix.
    input_counts: Mutex<VecDeque<(SessionId, usize)>>,
    deadlines: CodexDeadlines,
    active: ActiveAttempts,
    children: ActiveAttempts,
    /// The deployment's capture exchange, if it configured one. Each attempt
    /// announces itself on it and receives its own bounded feed, so capture is
    /// attributable per attempt rather than interleaved across them.
    capture: Option<CaptureExchange>,
    dispatch: Option<crate::DispatchObserver>,
    error_text: Option<crate::ProviderErrorText>,
    credential_owner: Option<std::sync::Arc<dyn crate::CredentialOwner>>,
    refused_chronology: chronology::RefusedChronology,
}

impl std::fmt::Debug for ProviderAdapter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderAdapter")
            .field("deadlines", &self.deadlines)
            .finish_non_exhaustive()
    }
}

impl ProviderAdapter {
    pub(crate) fn new(factory: ClientFactory, deadlines: CodexDeadlines, capacity: usize) -> Self {
        let mut children = ActiveAttempts::new(capacity);
        let mut active = ActiveAttempts::new(capacity);
        active.share_account(&mut children);
        Self {
            clients: ScopedClients::new(factory, deadlines),
            compatible_protocol: crate::CompatibleProtocol::OpenAi,
            service_tier: None,
            session_routing: SessionRouting::default(),
            input_counts: Mutex::default(),
            deadlines,
            active,
            children,
            capture: None,
            dispatch: None,
            error_text: None,
            credential_owner: None,
            refused_chronology: chronology::RefusedChronology::default(),
        }
    }

    fn request_body(
        &self,
        endpoint: &ProviderEndpoint,
        request: &ProviderRequest,
    ) -> Result<serde_json::Value, crate::RequestEncodingError> {
        crate::RequestEncoding::new(
            self.compatible_protocol,
            endpoint.cloudflare().cloned(),
            endpoint.watsonx_project().cloned(),
        )
        .with_service_tier(self.service_tier)
        .body(request)
    }

    pub(crate) fn set_service_tier(&mut self, tier: Option<crate::ServiceTier>) {
        self.service_tier = tier;
    }

    pub(crate) fn service_tier(&self) -> Option<crate::ServiceTier> {
        self.service_tier
    }

    pub(crate) fn set_compatible_protocol(&mut self, protocol: crate::CompatibleProtocol) {
        self.compatible_protocol = protocol;
    }

    pub(crate) fn clear_session_routing(&self, session: &SessionId) {
        self.session_routing.clear_session(session);
    }

    pub(crate) fn with_child_capacity(mut self, capacity: std::num::NonZeroUsize) -> Self {
        self.children = ActiveAttempts::new(capacity.get());
        self.active.share_account(&mut self.children);
        self
    }

    pub(crate) fn reserve_child<'a>(
        &self,
        limit: std::num::NonZeroUsize,
        observer: Option<Box<dyn FnMut(usize, bool) + Send + 'a>>,
    ) -> super::slot::Reserve<'a> {
        self.children.reserve_limited(limit.get(), observer)
    }

    /// Attach the deployment's capture exchange.
    ///
    /// Injected, never constructed here: raw-byte storage belongs to the
    /// capture consumer.
    /// Capture cannot change what the attempt does and cannot stall it — see
    /// [`crate::CaptureExchange`], which is a bounded non-blocking channel
    /// rather than a trait this crate calls into.
    pub fn with_capture(mut self, capture: CaptureExchange) -> Self {
        self.capture = Some(capture);
        self
    }

    pub(crate) fn with_dispatch(mut self, observer: crate::DispatchObserver) -> Self {
        self.dispatch = Some(observer);
        self
    }

    pub(crate) fn with_error_text(mut self, policy: crate::ProviderErrorText) -> Self {
        self.error_text = Some(policy);
        self
    }

    pub(crate) fn with_credential_owner(
        mut self,
        owner: std::sync::Arc<dyn crate::CredentialOwner>,
    ) -> Self {
        self.credential_owner = Some(owner);
        self
    }

    pub(crate) fn with_https_proxy(mut self, proxy: Option<crate::HttpsProxy>) -> Self {
        self.clients = self.clients.with_https_proxy(proxy);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_test_roots(mut self, roots: std::sync::Arc<rustls::RootCertStore>) -> Self {
        self.clients = self.clients.with_test_roots(roots);
        self
    }

    /// Open the one provider stream for one attempt.
    ///
    /// `stage` then `send` — same work, same order, split so a caller that must
    /// make the attempt durable before bytes leave can hold the staged half.
    pub async fn open(&self, input: AttemptInput) -> Result<ProviderOpen, CodexError> {
        Ok(self
            .stage(input)?
            .send(None, &mut None, &mut false, &mut false)
            .await)
    }

    /// How many attempts are streaming right now. Test-only: production has no
    /// business reading a live capacity count, and exposing one would invite a
    /// caller to race it.
    #[cfg(test)]
    pub(crate) fn active_len(&self) -> usize {
        self.active.len()
    }

    /// Every fallible pre-byte step: claim the capacity slot, serialize the
    /// body, assemble the request. Nothing here touches a socket.
    ///
    /// The slot claimed here is released by the private `AttemptSlot` guard's
    /// `Drop`: if the staged attempt is dropped unsent, or the stream it becomes
    /// terminates or is dropped, the slot frees itself. There is no release call
    /// a caller can forget, which is what makes cancellation safe.
    pub(crate) fn stage(&self, input: AttemptInput) -> Result<StagedAttempt, CodexError> {
        self.stage_reserved(input, None, None, false)
    }

    /// Wait for a free slot on this adapter and hold it for one attempt that
    /// [`Self::stage_reserved`] then stages.
    pub(crate) fn reserve<'a>(
        &self,
        observer: Option<Box<dyn FnMut(usize, bool) + Send + 'a>>,
    ) -> super::slot::Reserve<'a> {
        self.active.reserve_observed(observer)
    }

    /// The sticky-routing token a Codex request carries, and where the next
    /// one is kept.
    fn staged_turn(&self, input: &AttemptInput, session: Option<&SessionId>) -> Option<StagedTurn> {
        let ProviderRequest::ChatGptCodex(codex) = &input.request else {
            return None;
        };
        let handle = session
            .and_then(|session| {
                self.session_routing
                    .for_session(session, &input.lease, &input.endpoint)
            })
            .unwrap_or_else(|| codex.turn.clone());
        let account = input.lease.account().clone();
        let model = codex.model.model().clone();
        let sent = handle.header_for(&account, &model);
        Some(StagedTurn {
            handle,
            account,
            model,
            sent,
        })
    }

    fn remember_count(
        &self,
        session: Option<&SessionId>,
        request_fingerprint: Option<&crate::RequestFingerprint>,
    ) {
        if let (Some(session), Some(fp)) = (session, request_fingerprint) {
            if let Ok(mut counts) = self.input_counts.try_lock() {
                counts.retain(|(key, _)| key != session);
                if counts.len() >= 512 {
                    counts.pop_front();
                }
                counts.push_back((session.clone(), fp.input_count()));
            }
        }
    }

    /// [`Self::stage`], with the attempt's slot already reserved.
    pub(crate) fn stage_reserved(
        &self,
        mut input: AttemptInput,
        reservation: Option<super::slot::SlotReservation>,
        session: Option<&SessionId>,
        usage_only: bool,
    ) -> Result<StagedAttempt, CodexError> {
        input.prepare_replays()?;
        self.refused_chronology.apply(&mut input.request);
        crate::routes::request_validation::validate(&input.request).map_err(|reason| {
            CodexError::RequestBuild {
                reason: reason.to_owned(),
            }
        })?;
        let registry = if reservation
            .as_ref()
            .is_some_and(|held| held.belongs_to(&self.children))
        {
            &self.children
        } else {
            &self.active
        };
        let slot = registry
            .claim(&input.attempt, reservation)?
            .with_feedback(registry.clone());
        let family = input.request.family();

        verify_scope(&input, family)?;
        let projected = self
            .request_body(&input.endpoint, &input.request)
            .map_err(CodexError::RequestProjection)?;
        let endpoint = &input.endpoint;
        let ordinary =
            self.refused_chronology
                .fallback(&mut input.request, &projected, |request| {
                    self.request_body(endpoint, request)
                });
        let body = serde_json::to_string(&projected).map_err(|error| CodexError::RequestBuild {
            reason: error.to_string(),
        })?;

        // Snapshot sticky routing once: diagnostics and the actual HTTP request
        // must describe the same header, even if a response captures a token.
        let turn = self.staged_turn(&input, session);
        let affinity = super::gateway_headers::affinity(&input.request, endpoint.base());
        let turn_state = turn.as_ref().and_then(|turn| turn.sent.as_deref());
        let target_url = request_url(&input).map_err(|reason| CodexError::RequestBuild {
            reason: reason.into(),
        })?;
        let previous = session.and_then(|session| {
            let counts = self.input_counts.try_lock().ok()?;
            counts
                .iter()
                .find(|(key, _)| key == session)
                .map(|(_, count)| *count)
        });
        let request_fingerprint = (|| {
            crate::RequestFingerprint::at_boundary(
                &projected,
                &[
                    &format!("{family:?}"),
                    &target_url,
                    input.lease.account().as_str(),
                    input.lease.credential_version().as_str(),
                ],
                body.len(),
                previous,
            )?
            .with_routing(affinity.map(|(_, value)| value), turn_state)
        })();
        let decoder = decoder_for(&input, usage_only)?;
        let PooledClient {
            generation: client_generation,
            client,
        } = self.clients.for_attempt(&input.lease, &input.endpoint)?;
        let wire_bytes = u64::try_from(body.len()).unwrap_or(u64::MAX);
        let request = self.headers(&client, &input, family, turn_state)?;
        let request = match affinity {
            Some((name, value)) => request.header(name, value),
            None => request,
        }
        .body(body);

        self.remember_count(session, request_fingerprint.as_ref());
        let error_lease = Some(input.lease);
        Ok(StagedAttempt {
            clients: self.clients.clone(),
            client_generation,
            wire_bytes,
            request_fingerprint,
            diagnostic_model: input.request.model().clone(),
            diagnostic_session: None,
            request,
            error_text: self.error_text.clone(),
            error_lease,
            credential_owner: self.credential_owner.clone(),
            dispatch: self
                .dispatch
                .as_ref()
                .map(|observer| (observer.clone(), input.attempt.clone())),
            response_head: self.deadlines.response_head(),
            decoder,
            slot,
            // Opened HERE, at staging, so the consumer is told the attempt
            // exists before any byte leaves — and so a declined capture costs
            // nothing on the read path.
            capture: self
                .capture
                .as_ref()
                .and_then(|exchange| exchange.open(&input.attempt)),
            turn,
            ordinary,
        })
    }
}

/// One staged attempt: request assembled, slot held, no byte sent yet.
///
/// Not `Debug`: the assembled request carries the credential header.
#[allow(
    missing_debug_implementations,
    reason = "the staged request carries the credential header; a formatter would print it"
)]
pub(crate) struct StagedAttempt {
    clients: ScopedClients,
    client_generation: u64,
    wire_bytes: u64,
    request_fingerprint: Option<crate::RequestFingerprint>,
    diagnostic_session: Option<grapt_types::SessionId>,
    diagnostic_model: grapt_types::ModelRef,
    request: reqwest::RequestBuilder,
    error_text: Option<crate::ProviderErrorText>,
    error_lease: Option<CredentialLease>,
    credential_owner: Option<std::sync::Arc<dyn crate::CredentialOwner>>,
    dispatch: Option<(crate::DispatchObserver, grapt_types::PhysicalAttemptId)>,
    response_head: Duration,
    decoder: RouteDecoder,
    slot: AttemptSlot,
    capture: Option<crate::transport::capture::CaptureTap>,
    /// Where a Codex response's sticky-routing token is kept, for whom.
    turn: Option<StagedTurn>,
    /// What to send if the model refuses this request's inherited form.
    ordinary: Option<chronology::OrdinaryForm>,
}

struct StagedTurn {
    handle: crate::CodexTurn,
    account: AccountId,
    model: ModelId,
    sent: Option<String>,
}

/// The Codex route's sticky-routing header, in both directions.
const TURN_STATE_HEADER: &str = "x-codex-turn-state";

#[cfg(test)]
mod cache_tests;
