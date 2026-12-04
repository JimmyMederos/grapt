//! The only HTTP transport used by the CLI.

pub mod chatgpt;
mod claude_plugin;
mod connections;
mod ephemeral;
mod events;
mod exchange;
mod hook_import;
mod in_process;
mod mcp;
mod prompt;
mod reasoning;
pub(crate) mod route;
mod seat;
mod selection;
pub mod stall;
pub mod terminal;

use exchange::{bounded_body, json_response};
use in_process::{InProcess, LocalEvents};

use std::collections::VecDeque;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

pub use crate::failure::ApiClientError;
use grapt_api::u3a::ProjectListResponseDto;
use grapt_api::{
    InterruptRequestDto, SessionActiveResponseDto, SessionMessagesResponseDto, SessionResponseDto,
    SessionsResponseDto, WireId,
};
use grapt_client_transport::contract::Operation;
use grapt_client_transport::transport::WireRequest;
use grapt_client_transport::wire::PermissionWireId;
use grapt_schema::{Optional, OptionalNullable};
use grapt_types::SessionId;
use reqwest::{StatusCode, Url};
use rustls_platform_verifier::BuilderVerifierExt;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::{AdvisoryError, AdvisoryEvent, CliLimits, ClientCredential, DiscoveredService};

pub(crate) const REQUEST_ALLOWANCE: Duration = Duration::from_secs(30);
/// The longest an open event stream may stay silent before the CLI treats it
/// as ended and rebinds. A stream has no total allowance: it lives as long as
/// the turn it reports.
pub(crate) const EVENT_IDLE_ALLOWANCE: Duration = Duration::from_secs(60);
const MAX_ERROR_BODY_BYTES: usize = 8 * 1_024;
const MAX_RESPONSE_BODY_BYTES: usize = 16_777_216;
const MAX_PENDING_ADVISORIES: usize = 64;
/// Consecutive frames of unknown kinds a stream may deliver before a
/// recognized one. Each refreshes the idle allowance, so without this bound a
/// stream of nothing this client knows would hold a turn forever.
const MAX_CONSECUTIVE_SKIPPED_FRAMES: u64 = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientMode {
    RemoteTls,
    AttributedLoopback,
    Embedded,
    /// A service in this process, reached with no socket.
    InProcess,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientEndpoint {
    url: Url,
    mode: ClientMode,
}

impl ClientEndpoint {
    pub fn remote(value: &str) -> Result<Self, ApiClientError> {
        validate_endpoint(value, ClientMode::RemoteTls)
    }

    pub(crate) fn attributed_loopback(value: &str) -> Result<Self, ApiClientError> {
        validate_endpoint(value, ClientMode::AttributedLoopback)
    }

    #[cfg(feature = "loopback-testkit")]
    pub fn loopback_testkit(value: &str) -> Result<Self, ApiClientError> {
        validate_endpoint(value, ClientMode::AttributedLoopback)
    }

    /// The endpoint of a service in this process. Its URL names no host:
    /// nothing is ever connected to it.
    fn in_process() -> Result<Self, ApiClientError> {
        Ok(Self {
            url: Url::parse("http://in-process.invalid/")
                .map_err(|_| ApiClientError::InvalidEndpoint)?,
            mode: ClientMode::InProcess,
        })
    }

    pub fn mode(&self) -> ClientMode {
        self.mode
    }

    pub fn as_str(&self) -> &str {
        self.url.as_str()
    }

    fn route(&self, path: &str) -> Result<Url, ApiClientError> {
        self.url
            .join(path)
            .map_err(|_| ApiClientError::InvalidEndpoint)
    }
}

#[derive(Clone)]
pub struct ApiClient {
    endpoint: ClientEndpoint,
    backend: Backend,
    limits: CliLimits,
    embedded: Option<Arc<EmbeddedChild>>,
    /// Consecutive transport failures on this endpoint, shared by the
    /// durable re-reads that poll it and by every clone of the client.
    streak: Arc<std::sync::Mutex<stall::TransportStreak>>,
}

/// What carries this client's requests.
#[derive(Clone)]
enum Backend {
    Http(Http),
    InProcess(InProcess),
}

#[derive(Clone)]
struct Http {
    client: reqwest::Client,
    event_client: reqwest::Client,
    basic: Option<Arc<Credential>>,
}

impl Http {
    fn new(
        https_only: bool,
        request: Duration,
        idle: Duration,
        basic: Option<Credential>,
    ) -> Result<Self, ApiClientError> {
        Ok(Self {
            client: production_client(https_only, Allowance::Request(request))?,
            event_client: production_client(https_only, Allowance::EventStream(idle))?,
            basic: basic.map(Arc::new),
        })
    }

    fn authorized(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.basic {
            Some(credential) => request.basic_auth(&credential.username, Some(&credential.secret)),
            None => request,
        }
    }
}

struct EmbeddedChild {
    child: tokio::sync::Mutex<Option<tokio::process::Child>>,
    /// The child's stderr on its way to a log this command forwards.
    stderr: std::sync::Mutex<Option<crate::startup_stderr::Forward>>,
}

impl core::fmt::Debug for ApiClient {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("ApiClient")
            .field("endpoint", &self.endpoint)
            .field(
                "authenticated",
                &match &self.backend {
                    Backend::Http(http) => http.basic.is_some(),
                    Backend::InProcess(_) => true,
                },
            )
            .field("embedded", &self.embedded.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
struct Credential {
    username: String,
    secret: String,
}

#[derive(Debug)]
pub struct AdvisoryStream {
    body: EventBody,
    buffered: Vec<u8>,
    pending: VecDeque<AdvisoryEvent>,
    limits: CliLimits,
    /// Well-formed frames of a kind this client does not know, skipped.
    skipped_kinds: u64,
    /// Of those, how many arrived since the last recognized frame.
    consecutive_skips: u64,
}

impl ApiClient {
    pub fn remote(
        endpoint: ClientEndpoint,
        credential: &ClientCredential,
        limits: CliLimits,
    ) -> Result<Self, ApiClientError> {
        if endpoint.mode != ClientMode::RemoteTls {
            return Err(ApiClientError::InvalidEndpoint);
        }
        Ok(Self {
            endpoint,
            backend: Backend::Http(Http::new(
                true,
                REQUEST_ALLOWANCE,
                EVENT_IDLE_ALLOWANCE,
                Some(credential_from(credential)),
            )?),
            limits,
            embedded: None,
            streak: Arc::new(std::sync::Mutex::new(stall::TransportStreak::default())),
        })
    }

    pub fn from_discovered(
        discovered: &DiscoveredService,
        limits: CliLimits,
    ) -> Result<Self, ApiClientError> {
        let endpoint = ClientEndpoint::attributed_loopback(discovered.endpoint())?;
        let credential = discovered.credential();
        Ok(Self {
            endpoint,
            backend: Backend::Http(Http::new(
                false,
                REQUEST_ALLOWANCE,
                EVENT_IDLE_ALLOWANCE,
                Some(credential_from(credential)),
            )?),
            limits,
            embedded: None,
            streak: Arc::new(std::sync::Mutex::new(stall::TransportStreak::default())),
        })
    }

    /// Build the embedded client, handing the child back on every refusal so
    /// the caller can kill and reap it rather than rely on `kill_on_drop`.
    #[allow(clippy::result_large_err)] // the child is returned unboxed for its cleanup
    pub fn from_embedded(
        discovered: &DiscoveredService,
        child: tokio::process::Child,
        limits: CliLimits,
    ) -> Result<Self, (ApiClientError, tokio::process::Child)> {
        let expected = match child.id() {
            Some(pid) => pid,
            None => return Err((ApiClientError::MissingChildPid, child)),
        };
        let found = discovered.registration().owner().pid().value();
        if expected != found {
            return Err((
                ApiClientError::EmbeddedOwnerMismatch { expected, found },
                child,
            ));
        }
        let mut client = match Self::from_discovered(discovered, limits) {
            Ok(client) => client,
            Err(error) => return Err((error, child)),
        };
        client.endpoint.mode = ClientMode::Embedded;
        client.embedded = Some(Arc::new(EmbeddedChild {
            child: tokio::sync::Mutex::new(Some(child)),
            stderr: std::sync::Mutex::new(None),
        }));
        Ok(client)
    }

    /// A client of a service this process serves itself: every request and
    /// event stream reaches `host` with no socket, under `credential`.
    pub fn in_process(
        host: grapt_api::LocalHost,
        credential: grapt_client_transport::http::BasicCredential,
        limits: CliLimits,
    ) -> Result<Self, ApiClientError> {
        Self::in_process_within(
            host,
            credential,
            limits,
            REQUEST_ALLOWANCE,
            EVENT_IDLE_ALLOWANCE,
        )
    }

    fn in_process_within(
        host: grapt_api::LocalHost,
        credential: grapt_client_transport::http::BasicCredential,
        limits: CliLimits,
        request: Duration,
        idle: Duration,
    ) -> Result<Self, ApiClientError> {
        Ok(Self {
            endpoint: ClientEndpoint::in_process()?,
            backend: Backend::InProcess(InProcess::new(host, credential, request, idle)),
            limits,
            embedded: None,
            streak: Arc::new(std::sync::Mutex::new(stall::TransportStreak::default())),
        })
    }

    /// The in-process client with explicit allowances, for witnesses that
    /// drive an idle stream for well under a minute.
    #[cfg(feature = "loopback-testkit")]
    pub fn in_process_allowance(
        host: grapt_api::LocalHost,
        credential: grapt_client_transport::http::BasicCredential,
        limits: CliLimits,
        request: Duration,
        idle: Duration,
    ) -> Result<Self, ApiClientError> {
        Self::in_process_within(host, credential, limits, request, idle)
    }

    /// Whether the service this client talks to ends with this command: an
    /// embedded child it started, or a host in this very process.
    pub(crate) fn owns_service(&self) -> bool {
        self.embedded.is_some() || self.endpoint.mode == ClientMode::InProcess
    }

    /// Transfer the one owned child for explicit shutdown. Its stdin pipe
    /// stays open until shutdown starts, including across client clones.
    pub(crate) async fn take_embedded_child(&self) -> Option<tokio::process::Child> {
        let embedded = self.embedded.as_ref()?;
        embedded.child.lock().await.take()
    }

    /// Keep the owned child's stderr forwarding until shutdown finishes it.
    pub(crate) fn keep_stderr(&self, forward: crate::startup_stderr::Forward) {
        if let Some(embedded) = &self.embedded {
            *embedded
                .stderr
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(forward);
        }
    }

    /// The owned child's stderr forwarding, for shutdown to finish once the
    /// child has exited.
    pub(crate) fn take_stderr(&self) -> Option<crate::startup_stderr::Forward> {
        self.embedded.as_ref().and_then(|embedded| {
            embedded
                .stderr
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
        })
    }

    #[cfg(feature = "loopback-testkit")]
    pub fn loopback_testkit(
        endpoint: ClientEndpoint,
        limits: CliLimits,
    ) -> Result<Self, ApiClientError> {
        if endpoint.mode != ClientMode::AttributedLoopback {
            return Err(ApiClientError::InvalidEndpoint);
        }
        Ok(Self {
            endpoint,
            backend: Backend::Http(Http::new(
                false,
                REQUEST_ALLOWANCE,
                EVENT_IDLE_ALLOWANCE,
                None,
            )?),
            limits,
            embedded: None,
            streak: Arc::new(std::sync::Mutex::new(stall::TransportStreak::default())),
        })
    }

    /// The loopback test seam with explicit allowances: the stall witnesses
    /// drive one request allowance of a few seconds, not 30.
    #[cfg(feature = "loopback-testkit")]
    pub fn loopback_testkit_allowance(
        endpoint: ClientEndpoint,
        limits: CliLimits,
        request: Duration,
        idle: Duration,
    ) -> Result<Self, ApiClientError> {
        if endpoint.mode != ClientMode::AttributedLoopback {
            return Err(ApiClientError::InvalidEndpoint);
        }
        Ok(Self {
            endpoint,
            backend: Backend::Http(Http::new(false, request, idle, None)?),
            limits,
            embedded: None,
            streak: Arc::new(std::sync::Mutex::new(stall::TransportStreak::default())),
        })
    }

    /// The same client without a share in an embedded child's lifetime, for
    /// work that can outlive its caller, such as a run blocked in a write. The
    /// child stays owned by `self` and ends when `self` is dropped.
    pub(crate) fn without_child_ownership(&self) -> Self {
        Self {
            embedded: None,
            ..self.clone()
        }
    }

    pub fn endpoint(&self) -> &ClientEndpoint {
        &self.endpoint
    }

    pub const fn limits(&self) -> CliLimits {
        self.limits
    }

    pub async fn sessions(&self) -> Result<SessionsResponseDto, ApiClientError> {
        self.send_wire(&route::to(Operation::SessionList, None)?)
            .await
    }

    /// Newest-first user Sessions: subagent children are excluded, matching
    /// the oracle's continue selection (`parentID: null`, `order: desc`).
    pub async fn top_level_sessions(&self) -> Result<SessionsResponseDto, ApiClientError> {
        let request = route::to(Operation::SessionList, None)?
            .with_query("parentID", "null")
            .with_query("order", "desc");
        self.send_wire(&request).await
    }

    /// Continue the effective root-session query carried by the opaque cursor.
    pub(crate) async fn top_level_sessions_at(
        &self,
        cursor: &str,
    ) -> Result<SessionsResponseDto, ApiClientError> {
        let request = route::to(Operation::SessionList, None)?.with_query("cursor", cursor);
        self.send_wire(&request).await
    }

    pub async fn session_active(&self, session: &SessionId) -> Result<bool, ApiClientError> {
        let response: SessionActiveResponseDto = self
            .send_wire_resilient(&route::to(Operation::SessionActive, None)?)
            .await?;
        Ok(response
            .data()
            .get()
            .as_map()
            .keys()
            .any(|candidate| candidate.as_inner() == session))
    }

    pub async fn session_permissions(
        &self,
        session: &SessionId,
    ) -> Result<grapt_api::PermissionListResponseDto, ApiClientError> {
        self.send_wire_resilient(&route::to(Operation::SessionPermissionList, Some(session))?)
            .await
    }

    pub async fn session(&self, session: &SessionId) -> Result<SessionResponseDto, ApiClientError> {
        self.send_wire(&route::to(Operation::SessionGet, Some(session))?)
            .await
    }

    pub async fn messages(
        &self,
        session: &SessionId,
    ) -> Result<SessionMessagesResponseDto, ApiClientError> {
        self.send_wire_resilient(&route::history(session)?).await
    }

    /// The history page a `cursor` of an earlier page points at. The cursor
    /// carries its own order, so none is sent with it. A cursor is URL-safe
    /// base64; anything else is not a cursor this API issued.
    pub async fn messages_at(
        &self,
        session: &SessionId,
        cursor: &str,
    ) -> Result<SessionMessagesResponseDto, ApiClientError> {
        let url_safe = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_');
        if cursor.is_empty() || !cursor.bytes().all(url_safe) {
            return Err(ApiClientError::Decode);
        }
        self.send_wire_resilient(&route::history(session)?.with_query("cursor", cursor))
            .await
    }

    /// The projects the server knows, each with its worktree.
    pub async fn projects(&self) -> Result<ProjectListResponseDto, ApiClientError> {
        self.send_wire(&route::to(Operation::ProjectList, None)?)
            .await
    }

    /// Forks `session` at its current end; the response is the new child Session.
    pub async fn fork_session(
        &self,
        session: &SessionId,
    ) -> Result<SessionResponseDto, ApiClientError> {
        let request = route::json(
            route::to(Operation::SessionFork, Some(session))?,
            &serde_json::json!({}),
        )?;
        self.send_wire(&request).await
    }

    pub async fn interrupt(&self, session: &SessionId) -> Result<(), ApiClientError> {
        let body = InterruptRequestDto::new(
            OptionalNullable::absent(),
            Optional::absent(),
            Optional::absent(),
        );
        self.send_wire_empty(&route::json(
            route::to(Operation::SessionInterrupt, Some(session))?,
            &body,
        )?)
        .await
    }

    /// Renames the Session (its display title); the store's title rules
    /// apply server-side, so a refusal is the store's, not the wire's.
    pub async fn rename_session(
        &self,
        session: &SessionId,
        title: &str,
    ) -> Result<(), ApiClientError> {
        self.send_wire_empty(&route::json(
            route::to(Operation::SessionRename, Some(session))?,
            &serde_json::json!({"title": title}),
        )?)
        .await
    }

    /// Sets the Session's permission preset (its trust level).
    pub async fn select_preset(
        &self,
        session: &SessionId,
        preset: &str,
    ) -> Result<(), ApiClientError> {
        self.send_wire_empty(&route::json(
            route::to(Operation::SessionPresetSelect, Some(session))?,
            &serde_json::json!({"preset": preset}),
        )?)
        .await
    }

    /// Answers one pending permission request: `once` or `reject`.
    pub async fn reply_permission(
        &self,
        session: &SessionId,
        request: &PermissionWireId,
        reply: &str,
        message: Option<&str>,
    ) -> Result<(), ApiClientError> {
        let mut body = serde_json::json!({"reply": reply});
        if let Some(message) = message {
            body["message"] = Value::String(message.to_owned());
        }
        self.send_wire_empty(&route::json(
            route::permission_reply(session, request)?,
            &body,
        )?)
        .await
    }

    /// Reads one ordinary versioned API resource without introducing a second
    /// transport vocabulary in protocol adapters.
    pub(crate) async fn get_value(&self, request: &WireRequest) -> Result<Value, ApiClientError> {
        self.send_wire(request).await
    }

    pub fn wire_session(session: SessionId) -> Result<WireId<SessionId>, ApiClientError> {
        WireId::parse(session.to_string()).ok_or(ApiClientError::SessionWire)
    }

    /// Send a contract-addressed request and decode its JSON answer.
    pub(crate) async fn send_wire<R: DeserializeOwned>(
        &self,
        request: &WireRequest,
    ) -> Result<R, ApiClientError> {
        self.exchange_json(request).await
    }

    /// Send a contract-addressed request whose success carries no body.
    pub(crate) async fn send_wire_empty(
        &self,
        request: &WireRequest,
    ) -> Result<(), ApiClientError> {
        self.exchange_empty(request).await
    }

    /// The durable re-reads the run loop reissues after every advisory end
    /// and every idle tick: the same read is a re-read, never a new effect,
    /// so one transport failure may reissue it under the bounded streak in
    /// [`stall::TransportStreak`]. Admission, replies and prompts are never
    /// routed here, and a non-transport refusal empties the streak.
    pub(crate) async fn send_wire_resilient<R: DeserializeOwned>(
        &self,
        request: &WireRequest,
    ) -> Result<R, ApiClientError> {
        self.exchange_resilient(request).await
    }

    async fn exchange_resilient<R: DeserializeOwned>(
        &self,
        request: &WireRequest,
    ) -> Result<R, ApiClientError> {
        loop {
            // The budget is checked before every attempt: a re-read whose
            // full request allowance would cross it is never started, no
            // matter which of the shared re-reads asks for it.
            let gate = {
                let streak = self.streak();
                (!streak.may_reissue())
                    .then(|| (streak.failures(), streak.last_error().map(str::to_owned)))
            };
            if let Some((failures, last)) = gate {
                return Err(ApiClientError::TransportStalled {
                    failures,
                    service: self.endpoint.as_str().to_owned(),
                    last: last.unwrap_or_else(|| "no transport failure was recorded".to_owned()),
                });
            }
            let start = tokio::time::Instant::now();
            match self.exchange_json(request).await {
                Ok(response) => {
                    self.streak().reset();
                    return Ok(response);
                }
                Err(error) => {
                    let Some((last, is_timeout, is_connect)) = transport_failure(&error) else {
                        self.streak().reset();
                        return Err(error);
                    };
                    let waited = start.elapsed();
                    // A connect-kind failure may be the service dying under
                    // the embedded product — the child is the only proof of
                    // that, and a proven exit ends the run at once — and it
                    // buys the budget-clipped backoff. A timeout or a late
                    // body failure buys no backoff.
                    if is_connect && !is_timeout {
                        if let Some(status) = self.probe_embedded_exit().await {
                            return Err(ApiClientError::EmbeddedServiceExited { status });
                        }
                    }
                    let (backoff, stalled, failures, diagnostic) = {
                        let mut streak = self.streak();
                        let (backoff, stalled) =
                            streak.record_failure(waited, is_timeout, is_connect, last.clone());
                        (backoff, stalled, streak.failures(), streak.diagnostic_due())
                    };
                    if stalled {
                        return Err(ApiClientError::TransportStalled {
                            failures,
                            service: self.endpoint.as_str().to_owned(),
                            last,
                        });
                    }
                    if diagnostic {
                        eprintln!(
                            "grapt: the service at {} is not answering ({last}); retrying the durable reads — the run ends after {} consecutive transport failures or when the stall budget is spent",
                            self.endpoint.as_str(),
                            stall::MAX_CONSECUTIVE_TRANSPORT_FAILURES,
                        );
                    }
                    if !backoff.is_zero() {
                        tokio::time::sleep(backoff).await;
                    }
                }
            }
        }
    }

    fn streak(&self) -> std::sync::MutexGuard<'_, stall::TransportStreak> {
        self.streak
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The child is the only proof that an embedded service is gone: read
    /// it without waiting, and put it back when it is still running.
    async fn probe_embedded_exit(&self) -> Option<std::process::ExitStatus> {
        let embedded = self.embedded.as_ref()?;
        let mut slot = embedded.child.lock().await;
        let mut child = slot.take()?;
        match child.try_wait() {
            Ok(Some(status)) => Some(status),
            Ok(None) | Err(_) => {
                *slot = Some(child);
                None
            }
        }
    }
}

/// Where an open event stream's bytes come from.
#[derive(Debug)]
enum EventBody {
    Http(reqwest::Response),
    Local(LocalEvents),
}

impl AdvisoryStream {
    /// How many well-formed frames of an unknown kind this stream skipped.
    pub fn skipped_kinds(&self) -> u64 {
        self.skipped_kinds
    }

    pub async fn next(&mut self) -> Result<AdvisoryEvent, ApiClientError> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Ok(event);
            }
            let chunk = match &mut self.body {
                EventBody::Http(response) => response
                    .chunk()
                    .await
                    .map_err(ApiClientError::Transport)?
                    .map(|chunk| chunk.to_vec()),
                EventBody::Local(events) => events.next().await?,
            }
            .ok_or(ApiClientError::EventClosed)?;
            self.ingest(&chunk)?;
        }
    }

    fn ingest(&mut self, chunk: &[u8]) -> Result<(), ApiClientError> {
        let maximum = self.limits.values().sse_frame_bytes;
        for byte in chunk {
            self.buffered.push(*byte);
            if self.buffered.len() > maximum {
                return Err(ApiClientError::EventFrameTooLarge { maximum });
            }
            let delimiter = if self.buffered.ends_with(b"\r\n\r\n") {
                Some(4)
            } else if self.buffered.ends_with(b"\n\n") {
                Some(2)
            } else {
                None
            };
            if let Some(delimiter) = delimiter {
                let frame_length = self.buffered.len().saturating_sub(delimiter);
                self.buffered.truncate(frame_length);
                let frame = core::mem::take(&mut self.buffered);
                // A kind this client does not know is a newer server's
                // vocabulary, not a broken stream: skip it, as the TUI does,
                // rather than end the turn. Every other refusal (envelope,
                // identity, a known kind at an unexpected version) is still
                // an error, because that is real protocol drift.
                // Past the consecutive bound the stream has stopped making
                // progress for this client: it ends, so ACP rebinds and reads
                // durable truth under its own quiet-rebind bound.
                let event = match AdvisoryEvent::decode_sse(&frame, self.limits) {
                    Err(AdvisoryError::EventKind) => {
                        self.skipped_kinds = self.skipped_kinds.saturating_add(1);
                        self.consecutive_skips = self.consecutive_skips.saturating_add(1);
                        if self.consecutive_skips >= MAX_CONSECUTIVE_SKIPPED_FRAMES {
                            return Err(ApiClientError::EventClosed);
                        }
                        continue;
                    }
                    decoded => decoded?,
                };
                self.consecutive_skips = 0;
                if self.pending.len() >= MAX_PENDING_ADVISORIES {
                    return Err(ApiClientError::EventPendingBound {
                        maximum: MAX_PENDING_ADVISORIES,
                    });
                }
                self.pending.push_back(event);
            }
        }
        Ok(())
    }
}

fn credential_from(credential: &ClientCredential) -> Credential {
    let (username, secret) = credential.parts();
    Credential {
        username: username.to_owned(),
        secret: secret.to_owned(),
    }
}

/// A failure the same read may be reissued after, as its description and
/// whether it was a timeout or a failure to connect.
fn transport_failure(error: &ApiClientError) -> Option<(String, bool, bool)> {
    match error {
        ApiClientError::Transport(transport) => Some((
            transport.to_string(),
            transport.is_timeout(),
            transport.is_connect(),
        )),
        ApiClientError::Local(
            local @ (grapt_api::LocalError::TimedOut
            | grapt_api::LocalError::Dropped
            | grapt_api::LocalError::Failed(_)
            | grapt_api::LocalError::Releasing),
        ) => Some((
            local.to_string(),
            *local == grapt_api::LocalError::TimedOut,
            false,
        )),
        _ => None,
    }
}

/// A service with no connected provider answers a run as unavailable for
/// provider setup; that is a missing connection, not an outage.
fn provider_setup(status: StatusCode, detail: &str) -> bool {
    status == StatusCode::SERVICE_UNAVAILABLE
        && serde_json::from_str::<serde_json::Value>(detail).is_ok_and(|body| {
            body["_tag"] == "ServiceUnavailableError" && body["service"] == "provider-setup"
        })
}

fn validate_endpoint(value: &str, mode: ClientMode) -> Result<ClientEndpoint, ApiClientError> {
    let mut url = Url::parse(value).map_err(|_| ApiClientError::InvalidEndpoint)?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "" | "/")
    {
        return Err(ApiClientError::InvalidEndpoint);
    }
    match mode {
        ClientMode::RemoteTls if url.scheme() == "https" => {}
        ClientMode::AttributedLoopback if url.scheme() == "http" => {
            let host = url.host_str().ok_or(ApiClientError::InvalidEndpoint)?;
            let address = host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<IpAddr>()
                .map_err(|_| ApiClientError::InvalidEndpoint)?;
            if !address.is_loopback() {
                return Err(ApiClientError::InvalidEndpoint);
            }
        }
        _ => return Err(ApiClientError::InvalidEndpoint),
    }
    url.set_path("/");
    Ok(ClientEndpoint { url, mode })
}

/// How long one request may take. reqwest's total timeout covers the whole
/// response body, so a streamed body needs its own client.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Allowance {
    /// Connect and complete the response within the carried total.
    Request(Duration),
    /// Unbounded total; each read within the carried idle bound.
    EventStream(Duration),
}

pub(crate) fn production_client(
    https_only: bool,
    allowance: Allowance,
) -> Result<reqwest::Client, ApiClientError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| ApiClientError::Tls(error.to_string()))?;
    let tls = builder
        .with_platform_verifier()
        .map_err(|error| ApiClientError::Tls(error.to_string()))?
        .with_no_client_auth();
    let builder = reqwest::Client::builder().connect_timeout(REQUEST_ALLOWANCE);
    let builder = match allowance {
        Allowance::Request(total) => builder.timeout(total),
        Allowance::EventStream(idle) => builder.read_timeout(idle),
    };
    let builder = builder
        .pool_max_idle_per_host(0)
        .pool_idle_timeout(None)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .use_preconfigured_tls(tls);
    let builder = if https_only {
        builder.https_only(true)
    } else {
        builder
    };
    builder
        .build()
        .map_err(|error| ApiClientError::Build(error.to_string()))
}
