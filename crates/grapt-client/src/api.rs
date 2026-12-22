//! The asynchronous client of the versioned API: one request vocabulary over
//! a loopback endpoint, a remote HTTPS service, or a service in this process.
//!
//! Every request is the contract's [`WireRequest`]; whichever backend carries
//! it, its credential and headers are the same and its answer is read under
//! the same bounds. The durable re-reads a run reissues share one bounded
//! transport streak ([`stall::TransportStreak`]), and a service this client's
//! owner started is asked whether it exited before a connect failure is
//! retried.

mod busy;
mod configuration;
mod connections;
mod error;
mod events;
mod exchange;
pub mod prompt;
mod reasoning;
pub mod route;
mod seat;
mod selection;
pub mod stall;

use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

pub use error::{AdvisoryError, ApiClientError};
pub use events::EventBody;
use exchange::{bounded_body, json_response};

use grapt_api::wire::ProjectListResponseDto;
use grapt_api::{
    InterruptRequestDto, SessionActiveResponseDto, SessionMessagesResponseDto, SessionResponseDto,
    SessionsResponseDto, WireId,
};
use grapt_schema::{Optional, OptionalNullable};
use grapt_types::SessionId;
use http::StatusCode;
use serde::de::DeserializeOwned;
use serde_json::Value;
use url::Url;

use crate::contract::{CatalogOperation, Operation, PermissionOperation, SessionOperation};
use crate::http::{
    AsyncReply, BasicCredential, Endpoint, ReplyAllowance, ReplyHead, RequestTarget,
};
#[cfg(feature = "remote-tls")]
use crate::http::{RemoteTls, TlsBuildError, TlsReply};
use crate::local::{AsyncLocal, LocalEvents};
use crate::transport::WireRequest;
use crate::wire::PermissionWireId;

pub const REQUEST_ALLOWANCE: Duration = Duration::from_secs(30);
/// The longest an open event stream may stay silent before the client treats
/// it as ended and rebinds. A stream has no total allowance: it lives as long
/// as the turn it reports.
pub const EVENT_IDLE_ALLOWANCE: Duration = Duration::from_secs(60);
pub const MAX_ERROR_BODY_BYTES: usize = 8 * 1_024;
pub const MAX_RESPONSE_BODY_BYTES: usize = 16_777_216;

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

    pub fn attributed_loopback(value: &str) -> Result<Self, ApiClientError> {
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

    /// The address a loopback endpoint names, its port explicit even where
    /// the URL leaves the scheme's default implied.
    fn socket(&self) -> Result<std::net::SocketAddr, ApiClientError> {
        let address = self
            .url
            .host_str()
            .map(|host| host.trim_start_matches('[').trim_end_matches(']'))
            .and_then(|host| host.parse::<IpAddr>().ok());
        match (address, self.url.port_or_known_default()) {
            (Some(address), Some(port)) => Ok(std::net::SocketAddr::new(address, port)),
            _ => Err(ApiClientError::InvalidEndpoint),
        }
    }

    /// The URL `request` resolves to under this endpoint's root. Contract
    /// paths are absolute; they are joined below the root so an endpoint
    /// mounted under a path prefix keeps it. The query is form-encoded, the
    /// spelling every socket backend sends.
    fn locate(&self, request: &WireRequest) -> Result<Url, ApiClientError> {
        let mut url = self
            .url
            .join(request.path().trim_start_matches('/'))
            .map_err(|_| ApiClientError::InvalidEndpoint)?;
        if !request.query().is_empty() {
            url.query_pairs_mut().extend_pairs(
                request
                    .query()
                    .iter()
                    .map(|(key, value)| (key.as_str(), value.as_str())),
            );
        }
        Ok(url)
    }
}

/// A service process the client's owner started and ends. A connect failure
/// on its endpoint may be the service dying, and only the process can prove
/// that: a proven exit ends a re-read at once instead of retrying it.
pub trait OwnedService: Send + Sync {
    /// The service's exit status when it has already exited; never waits.
    fn exited(&self)
        -> Pin<Box<dyn Future<Output = Option<std::process::ExitStatus>> + Send + '_>>;
}

#[derive(Clone)]
pub struct ApiClient {
    endpoint: ClientEndpoint,
    backend: Backend,
    /// The largest request body this client sends.
    body_bound: usize,
    request_allowance: Duration,
    event_idle: Duration,
    owned: Option<Arc<dyn OwnedService>>,
    /// Consecutive transport failures on this endpoint, shared by the
    /// durable re-reads that poll it and by every clone of the client.
    streak: Arc<std::sync::Mutex<stall::TransportStreak>>,
}

/// What carries this client's requests.
#[derive(Clone)]
enum Backend {
    Loopback(Endpoint),
    #[cfg(feature = "remote-tls")]
    Remote(RemoteTls),
    InProcess(AsyncLocal),
}

impl core::fmt::Debug for ApiClient {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("ApiClient")
            .field("endpoint", &self.endpoint)
            .field(
                "authenticated",
                &match &self.backend {
                    Backend::Loopback(loopback) => loopback.authenticated(),
                    #[cfg(feature = "remote-tls")]
                    Backend::Remote(_) => true,
                    Backend::InProcess(_) => true,
                },
            )
            .field("embedded", &self.owned.is_some())
            .finish_non_exhaustive()
    }
}

impl ApiClient {
    /// A client of the remote HTTPS service at `endpoint`.
    #[cfg(feature = "remote-tls")]
    pub fn remote(
        endpoint: ClientEndpoint,
        credential: (&str, &str),
        body_bound: usize,
    ) -> Result<Self, ApiClientError> {
        if endpoint.mode != ClientMode::RemoteTls {
            return Err(ApiClientError::InvalidEndpoint);
        }
        let remote = RemoteTls::new(REQUEST_ALLOWANCE, EVENT_IDLE_ALLOWANCE, credential).map_err(
            |error| match error {
                TlsBuildError::Tls(reason) => ApiClientError::Tls(reason),
                TlsBuildError::Http(reason) => ApiClientError::Build(reason),
            },
        )?;
        Ok(Self::over(
            endpoint,
            Backend::Remote(remote),
            body_bound,
            REQUEST_ALLOWANCE,
            EVENT_IDLE_ALLOWANCE,
        ))
    }

    /// A client of the loopback service at `endpoint`, under `credential`
    /// and these allowances.
    pub fn loopback(
        endpoint: ClientEndpoint,
        credential: Option<(&str, &str)>,
        body_bound: usize,
        request: Duration,
        idle: Duration,
    ) -> Result<Self, ApiClientError> {
        let credential = credential
            .map(|(username, secret)| BasicCredential::new(username, secret))
            .transpose()
            .map_err(|error| ApiClientError::Build(error.to_string()))?;
        let backend = Backend::Loopback(Endpoint::new(endpoint.socket()?, credential));
        Ok(Self::over(endpoint, backend, body_bound, request, idle))
    }

    /// A client of a service this process serves itself: every request and
    /// event stream reaches `host` with no socket, under `credential`.
    pub fn in_process(
        host: grapt_api::LocalHost,
        credential: BasicCredential,
        body_bound: usize,
        request: Duration,
        idle: Duration,
    ) -> Result<Self, ApiClientError> {
        let backend = Backend::InProcess(AsyncLocal::new(host, credential, idle));
        Ok(Self::over(
            ClientEndpoint::in_process()?,
            backend,
            body_bound,
            request,
            idle,
        ))
    }

    fn over(
        endpoint: ClientEndpoint,
        backend: Backend,
        body_bound: usize,
        request: Duration,
        idle: Duration,
    ) -> Self {
        Self {
            endpoint,
            backend,
            body_bound,
            request_allowance: request,
            event_idle: idle,
            owned: None,
            streak: Arc::new(std::sync::Mutex::new(stall::TransportStreak::default())),
        }
    }

    /// The same loopback client, serving a service its owner started and
    /// ends: the endpoint is embedded, and `service` is asked whether it
    /// exited before a connect failure is retried.
    pub fn owning(mut self, service: Arc<dyn OwnedService>) -> Self {
        self.endpoint.mode = ClientMode::Embedded;
        self.owned = Some(service);
        self
    }

    /// Whether the service this client talks to ends with its owner: an
    /// embedded child it started, or a host in this very process.
    pub fn owns_service(&self) -> bool {
        self.owned.is_some() || self.endpoint.mode == ClientMode::InProcess
    }

    /// The same client without a share in an owned service's lifetime.
    pub fn without_owned_service(&self) -> Self {
        Self {
            owned: None,
            ..self.clone()
        }
    }

    async fn open_loopback(
        &self,
        endpoint: &Endpoint,
        request: &WireRequest,
        headers: &[(&str, String)],
        accept: &str,
        allowance: ReplyAllowance,
    ) -> Result<(ReplyHead, AsyncReply), ApiClientError> {
        let url = self.endpoint.locate(request)?;
        let name = format!("{} {url}", request.operation().method().as_str());
        let target = &url[url::Position::BeforePath..];
        endpoint
            .open(
                request,
                RequestTarget {
                    target,
                    name,
                    headers,
                    accept,
                    allowance,
                },
            )
            .await
            .map_err(ApiClientError::Transport)
    }

    pub fn endpoint(&self) -> &ClientEndpoint {
        &self.endpoint
    }

    pub async fn sessions(&self) -> Result<SessionsResponseDto, ApiClientError> {
        self.send_wire_retry_busy(&route::to(
            Operation::Session(SessionOperation::List),
            None,
        )?)
        .await
    }

    /// Newest-first user Sessions: subagent children are excluded, matching
    /// the oracle's continue selection (`parentID: null`, `order: desc`).
    pub async fn top_level_sessions(&self) -> Result<SessionsResponseDto, ApiClientError> {
        let request = route::to(Operation::Session(SessionOperation::List), None)?
            .with_query("parentID", "null")
            .with_query("order", "desc");
        self.send_wire_retry_busy(&request).await
    }

    /// Continue the effective root-session query carried by the opaque cursor.
    pub async fn top_level_sessions_at(
        &self,
        cursor: &str,
    ) -> Result<SessionsResponseDto, ApiClientError> {
        let request = route::to(Operation::Session(SessionOperation::List), None)?
            .with_query("cursor", cursor);
        self.send_wire_retry_busy(&request).await
    }

    pub async fn session_active(&self, session: &SessionId) -> Result<bool, ApiClientError> {
        let response: SessionActiveResponseDto = self
            .send_wire_resilient(&route::to(
                Operation::Session(SessionOperation::Active),
                None,
            )?)
            .await?;
        let wanted = WireId::parse(session.to_string());
        Ok(response
            .data()
            .get()
            .as_map()
            .keys()
            .any(|candidate| wanted.as_ref() == Some(candidate)))
    }

    pub async fn session_permissions(
        &self,
        session: &SessionId,
    ) -> Result<grapt_api::PermissionListResponseDto, ApiClientError> {
        self.send_wire_resilient(&route::to(
            Operation::Permission(PermissionOperation::SessionList),
            Some(session),
        )?)
        .await
    }

    pub async fn session(&self, session: &SessionId) -> Result<SessionResponseDto, ApiClientError> {
        self.send_wire_retry_busy(&route::to(
            Operation::Session(SessionOperation::Get),
            Some(session),
        )?)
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
        self.send_wire(&route::to(
            Operation::Catalog(CatalogOperation::ProjectList),
            None,
        )?)
        .await
    }

    /// Forks `session` at its current end; the response is the new child Session.
    pub async fn fork_session(
        &self,
        session: &SessionId,
    ) -> Result<SessionResponseDto, ApiClientError> {
        let request = route::json(
            route::to(Operation::Session(SessionOperation::Fork), Some(session))?,
            &serde_json::json!({}),
        )?;
        self.send_wire(&request).await
    }

    pub async fn interrupt(&self, session: &SessionId) -> Result<(), ApiClientError> {
        let body = InterruptRequestDto::new(
            OptionalNullable::absent(),
            Optional::absent(),
            Optional::absent(),
            Optional::absent(),
        );
        self.send_interrupt(session, &body).await
    }

    /// Stop one client's own input. Still queued, `input` is withdrawn and
    /// nothing else stops; once promoted, its execution stops. Either way
    /// input admitted by other clients then resumes.
    pub async fn stop_input(&self, session: &SessionId, input: &str) -> Result<(), ApiClientError> {
        let input =
            grapt_api::wire::WireId::parse(input.to_owned()).ok_or(ApiClientError::Decode)?;
        let body = InterruptRequestDto::new(
            OptionalNullable::absent(),
            Optional::present(true),
            Optional::absent(),
            Optional::present(input),
        );
        self.send_interrupt(session, &body).await
    }

    async fn send_interrupt(
        &self,
        session: &SessionId,
        body: &InterruptRequestDto,
    ) -> Result<(), ApiClientError> {
        self.send_wire_empty(&route::json(
            route::to(
                Operation::Session(SessionOperation::Interrupt),
                Some(session),
            )?,
            body,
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
            route::to(Operation::Session(SessionOperation::Rename), Some(session))?,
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
            route::to(
                Operation::Session(SessionOperation::PresetSelect),
                Some(session),
            )?,
            &serde_json::json!({"preset": preset}),
        )?)
        .await
    }

    pub async fn select_session_mode(
        &self,
        session: &SessionId,
        mode: grapt_types::SessionMode,
    ) -> Result<(), ApiClientError> {
        self.select_preset(session, mode.as_str()).await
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
    pub async fn get_value(&self, request: &WireRequest) -> Result<Value, ApiClientError> {
        self.send_wire(request).await
    }

    pub fn wire_session(session: SessionId) -> Result<WireId<SessionId>, ApiClientError> {
        WireId::parse(session.to_string()).ok_or(ApiClientError::SessionWire)
    }

    /// Send a contract-addressed request and decode its JSON answer.
    pub async fn send_wire<R: DeserializeOwned>(
        &self,
        request: &WireRequest,
    ) -> Result<R, ApiClientError> {
        self.exchange_json(request).await
    }

    /// Send a contract-addressed request whose success carries no body.
    pub async fn send_wire_empty(&self, request: &WireRequest) -> Result<(), ApiClientError> {
        self.exchange(request).send_empty().await
    }

    /// Send a read-only request that may answer `503 history-read` when the
    /// server's snapshot reader pool is momentarily busy. Retries only that
    /// typed `503` under [`busy::BusyRetry`], waiting at least `Retry-After`
    /// with backoff, and returns the original `503` when the budget is spent.
    pub(super) async fn send_wire_retry_busy<R: DeserializeOwned>(
        &self,
        request: &WireRequest,
    ) -> Result<R, ApiClientError> {
        let mut busy = busy::BusyRetry::default();
        loop {
            let start = tokio::time::Instant::now();
            match self.exchange_json_with_retry_after(request).await {
                Ok(response) => return Ok(response),
                Err((error, retry_after)) if busy::is_history_read_unavailable(&error) => {
                    let Some(delay) = busy.next_delay(start.elapsed(), retry_after) else {
                        return Err(error);
                    };
                    if busy.diagnostic_due() {
                        eprintln!(
                            "grapt: the service at {} is busy (history-read); retrying the read after {}s",
                            self.endpoint.as_str(),
                            delay.as_secs().max(1),
                        );
                    }
                    tokio::time::sleep(delay).await;
                }
                Err((error, _)) => return Err(error),
            }
        }
    }

    /// The durable re-reads the run loop reissues after every advisory end
    /// and every idle tick: the same read is a re-read, never a new effect,
    /// so one transport failure may reissue it under the bounded streak in
    /// [`stall::TransportStreak`], and a transient `503 history-read` retries
    /// under [`busy::BusyRetry`] without ending in `TransportStalled`.
    /// Admission, replies and prompts are never routed here, and a
    /// non-transport refusal empties the transport streak.
    pub async fn send_wire_resilient<R: DeserializeOwned>(
        &self,
        request: &WireRequest,
    ) -> Result<R, ApiClientError> {
        self.exchange_resilient(request).await
    }

    async fn exchange_resilient<R: DeserializeOwned>(
        &self,
        request: &WireRequest,
    ) -> Result<R, ApiClientError> {
        let mut busy = busy::BusyRetry::default();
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
            match self.exchange_json_with_retry_after(request).await {
                Ok(response) => {
                    self.streak().reset();
                    return Ok(response);
                }
                Err((error, retry_after)) if busy::is_history_read_unavailable(&error) => {
                    // The server answered over HTTP, so transport is alive;
                    // keep busy retries bounded separately and return the
                    // original 503 if the server stays busy.
                    self.streak().reset();
                    let Some(delay) = busy.next_delay(start.elapsed(), retry_after) else {
                        return Err(error);
                    };
                    if busy.diagnostic_due() {
                        eprintln!(
                            "grapt: the service at {} is busy (history-read); retrying the read after {}s",
                            self.endpoint.as_str(),
                            delay.as_secs().max(1),
                        );
                    }
                    tokio::time::sleep(delay).await;
                }
                Err((error, _)) => {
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

    /// The owned service is the only proof that it is gone: ask it without
    /// waiting.
    async fn probe_embedded_exit(&self) -> Option<std::process::ExitStatus> {
        self.owned.as_ref()?.exited().await
    }
}

/// A failure the same read may be reissued after, as its description and
/// whether it was a timeout or a failure to connect.
fn transport_failure(error: &ApiClientError) -> Option<(String, bool, bool)> {
    match error {
        ApiClientError::Transport(failure) => Some((
            failure.to_string(),
            failure.is_timeout(),
            failure.is_connect(),
        )),
        ApiClientError::Local(
            local @ (grapt_api::LocalError::TimedOut
            | grapt_api::LocalError::Dropped
            | grapt_api::LocalError::Failed(_)
            | grapt_api::LocalError::StreamFailed(_)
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
