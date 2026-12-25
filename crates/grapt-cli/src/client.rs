//! The CLI's client of the versioned API: the shared [`grapt_client::api`]
//! client, under this command's limits, owning the service child it started
//! when it started one.

pub mod chatgpt;
mod ephemeral;
mod events;
pub mod terminal;

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use grapt_client::api::{self, EventBody, OwnedService, EVENT_IDLE_ALLOWANCE, REQUEST_ALLOWANCE};
use grapt_client::transport::SseFramer;

pub use crate::failure::ApiClientError;
pub use grapt_client::api::{ClientEndpoint, ClientMode};

use crate::{AdvisoryError, AdvisoryEvent, CliLimits, ClientCredential, DiscoveredService};

const MAX_PENDING_ADVISORIES: usize = 64;
/// Consecutive frames of unknown kinds a stream may deliver before a
/// recognized one. Each refreshes the idle allowance, so without this bound a
/// stream of nothing this client knows would hold a turn forever.
const MAX_CONSECUTIVE_SKIPPED_FRAMES: u64 = 256;

/// The shared API client under this command's limits. Every request it sends
/// is the shared client's; what this type adds is the service child an
/// embedded or ephemeral command started, which it alone may take, keep the
/// stderr of, and end.
#[derive(Clone)]
pub struct ApiClient {
    api: api::ApiClient,
    limits: CliLimits,
    embedded: Option<Arc<EmbeddedChild>>,
}

impl std::ops::Deref for ApiClient {
    type Target = api::ApiClient;

    fn deref(&self) -> &api::ApiClient {
        &self.api
    }
}

impl core::fmt::Debug for ApiClient {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.api.fmt(formatter)
    }
}

struct EmbeddedChild {
    child: tokio::sync::Mutex<Option<tokio::process::Child>>,
    /// The child's stderr on its way to a log this command forwards.
    stderr: std::sync::Mutex<Option<crate::startup_stderr::Forward>>,
    /// Remembered once `try_wait()` observes exit so repeated callers keep
    /// seeing the exit status after the child handle is reaped.
    exited: std::sync::OnceLock<std::process::ExitStatus>,
}

impl OwnedService for EmbeddedChild {
    /// The child is the only proof that an embedded service is gone: read
    /// it without waiting, and put it back when it is still running.
    fn exited(
        &self,
    ) -> Pin<Box<dyn Future<Output = Option<std::process::ExitStatus>> + Send + '_>> {
        Box::pin(async move {
            if let Some(status) = self.exited.get() {
                return Some(*status);
            }
            let mut slot = self.child.lock().await;
            if let Some(status) = self.exited.get() {
                return Some(*status);
            }
            let mut child = slot.take()?;
            match child.try_wait() {
                Ok(Some(status)) => {
                    let _ = self.exited.set(status);
                    Some(status)
                }
                Ok(None) | Err(_) => {
                    *slot = Some(child);
                    None
                }
            }
        })
    }
}

#[derive(Debug)]
pub struct AdvisoryStream {
    body: EventBody,
    framer: SseFramer,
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
        let api =
            api::ApiClient::remote(endpoint, credential.parts(), limits.values().stdin_bytes)?;
        Ok(Self::unowned(api, limits))
    }

    pub fn from_discovered(
        discovered: &DiscoveredService,
        limits: CliLimits,
    ) -> Result<Self, ApiClientError> {
        let endpoint = ClientEndpoint::attributed_loopback(discovered.endpoint())?;
        Self::loopback_within(
            endpoint,
            Some(discovered.credential().parts()),
            limits,
            REQUEST_ALLOWANCE,
            EVENT_IDLE_ALLOWANCE,
        )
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
        match Self::from_discovered(discovered, limits) {
            Ok(client) => Ok(client.owning(child)),
            Err(error) => Err((error, child)),
        }
    }

    /// The same client, owning `child` as the service it talks to.
    fn owning(self, child: tokio::process::Child) -> Self {
        let embedded = Arc::new(EmbeddedChild {
            child: tokio::sync::Mutex::new(Some(child)),
            stderr: std::sync::Mutex::new(None),
            exited: std::sync::OnceLock::new(),
        });
        Self {
            api: self.api.owning(embedded.clone()),
            limits: self.limits,
            embedded: Some(embedded),
        }
    }

    fn unowned(api: api::ApiClient, limits: CliLimits) -> Self {
        Self {
            api,
            limits,
            embedded: None,
        }
    }

    /// A client of a service this process serves itself: every request and
    /// event stream reaches `host` with no socket, under `credential`.
    pub fn in_process(
        host: grapt_api::LocalHost,
        credential: grapt_client::http::BasicCredential,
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
        credential: grapt_client::http::BasicCredential,
        limits: CliLimits,
        request: Duration,
        idle: Duration,
    ) -> Result<Self, ApiClientError> {
        let api = api::ApiClient::in_process(
            host,
            credential,
            limits.values().stdin_bytes,
            request,
            idle,
        )?;
        Ok(Self::unowned(api, limits))
    }

    /// The in-process client with explicit allowances, for witnesses that
    /// drive an idle stream for well under a minute.
    #[cfg(feature = "loopback-testkit")]
    pub fn in_process_allowance(
        host: grapt_api::LocalHost,
        credential: grapt_client::http::BasicCredential,
        limits: CliLimits,
        request: Duration,
        idle: Duration,
    ) -> Result<Self, ApiClientError> {
        Self::in_process_within(host, credential, limits, request, idle)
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
        Self::loopback_testkit_allowance(endpoint, limits, REQUEST_ALLOWANCE, EVENT_IDLE_ALLOWANCE)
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
        if endpoint.mode() != ClientMode::AttributedLoopback {
            return Err(ApiClientError::InvalidEndpoint);
        }
        Self::loopback_within(endpoint, None, limits, request, idle)
    }

    /// A client of the loopback service at `endpoint`, under `credential`
    /// and these allowances.
    pub(crate) fn loopback_within(
        endpoint: ClientEndpoint,
        credential: Option<(&str, &str)>,
        limits: CliLimits,
        request: Duration,
        idle: Duration,
    ) -> Result<Self, ApiClientError> {
        let api = api::ApiClient::loopback(
            endpoint,
            credential,
            limits.values().stdin_bytes,
            request,
            idle,
        )?;
        Ok(Self::unowned(api, limits))
    }

    /// The same client without a share in an embedded child's lifetime, for
    /// work that can outlive its caller, such as a run blocked in a write. The
    /// child stays owned by `self` and ends when `self` is dropped.
    pub(crate) fn without_child_ownership(&self) -> Self {
        Self::unowned(self.api.without_owned_service(), self.limits)
    }

    /// The same client for a task that watches a run; see
    /// [`grapt_client::api::observer`].
    pub(crate) fn observing(&self) -> Self {
        Self {
            api: self.api.observing(),
            ..self.clone()
        }
    }

    pub const fn limits(&self) -> CliLimits {
        self.limits
    }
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
            let chunk = self
                .body
                .chunk()
                .await?
                .ok_or(ApiClientError::EventClosed)?;
            self.ingest(&chunk)?;
        }
    }

    fn ingest(&mut self, mut chunk: &[u8]) -> Result<(), ApiClientError> {
        while let Some(frame) =
            self.framer
                .next(&mut chunk)
                .map_err(|error| ApiClientError::EventFrameTooLarge {
                    maximum: error.bound,
                })?
        {
            if crate::events::is_comment_frame(frame) {
                continue;
            }
            // A kind this client does not know is a newer server's
            // vocabulary, not a broken stream: skip it, as the TUI does,
            // rather than end the turn. Every other refusal (envelope,
            // identity, a known kind at an unexpected version) is still
            // an error, because that is real protocol drift.
            // Past the consecutive bound the stream has stopped making
            // progress for this client: it ends, so ACP rebinds and reads
            // durable truth under its own quiet-rebind bound.
            let event = match AdvisoryEvent::decode_sse(frame, self.limits) {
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
        Ok(())
    }
}

#[cfg(test)]
mod tests;
