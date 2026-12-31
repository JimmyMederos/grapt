//! Shared ACP API client slot with single-flight reconnect on connect refusal.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use grapt_api::SessionResponseDto;
use grapt_client::WireRequest;
use grapt_types::{SessionId, SessionMode};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::{Mutex, RwLock};
use tokio::time::Instant;

use crate::client::AdvisoryStream;
use crate::{ApiClient, ApiClientError, CliLimits, CommandFailure};
use grapt_client::api::SessionActivity;

/// Minimum interval between repeated failed reconnect attempts so a down or
/// misconfigured service cannot be relaunched back-to-back in a tight loop.
const RECONNECT_FAILURE_COOLDOWN: Duration = Duration::from_secs(5);

pub(crate) type ReconnectFuture =
    Pin<Box<dyn Future<Output = Result<ApiClient, CommandFailure>> + Send>>;
pub(crate) type Reconnector = Arc<dyn Fn() -> ReconnectFuture + Send + Sync>;

/// Reconnect policy separating passive discovery (used by background window
/// leases so a deliberately stopped service is never resurrected on a timer)
/// from active recovery (used by explicit client RPC requests).
#[derive(Clone, Default)]
pub(crate) struct ReconnectPolicy {
    pub(crate) ensure_running: Option<Reconnector>,
    pub(crate) discover_only: Option<Reconnector>,
}

impl ReconnectPolicy {
    pub(crate) fn discover_only(discover: Reconnector) -> Self {
        Self {
            ensure_running: None,
            discover_only: Some(discover),
        }
    }

    pub(crate) fn with_restart(ensure_running: Reconnector, discover_only: Reconnector) -> Self {
        Self {
            ensure_running: Some(ensure_running),
            discover_only: Some(discover_only),
        }
    }
}

#[derive(Clone, Copy)]
enum ReconnectMode {
    /// Background maintenance: only attach to an already-running service.
    DiscoverOnly,
    /// Explicit client RPC: may ensure a detached service is running.
    EnsureRunning,
}

#[derive(Default)]
struct ReconnectCooldown {
    discover_failed_at: Option<Instant>,
    restart_failed_at: Option<Instant>,
}

impl ReconnectCooldown {
    fn failed_at(&self, mode: ReconnectMode) -> Option<Instant> {
        match mode {
            ReconnectMode::DiscoverOnly => self.discover_failed_at,
            ReconnectMode::EnsureRunning => self.restart_failed_at,
        }
    }

    fn record_failure(&mut self, mode: ReconnectMode, at: Instant) {
        match mode {
            ReconnectMode::DiscoverOnly => self.discover_failed_at = Some(at),
            ReconnectMode::EnsureRunning => self.restart_failed_at = Some(at),
        }
    }

    fn clear(&mut self) {
        self.discover_failed_at = None;
        self.restart_failed_at = None;
    }
}

/// Holds the active [`ApiClient`] for an ACP connection and transparently
/// replaces it when a borrowed service disappears before a TCP connection is
/// made (`TransportStage::Connect`).
pub(crate) struct ClientSlot {
    limits: CliLimits,
    current: RwLock<(u64, ApiClient)>,
    reconnect_gate: Mutex<ReconnectCooldown>,
    policy: ReconnectPolicy,
    failure_cooldown: Duration,
}

impl std::fmt::Debug for ClientSlot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClientSlot")
            .field("can_restart", &self.policy.ensure_running.is_some())
            .field("can_discover", &self.policy.discover_only.is_some())
            .finish_non_exhaustive()
    }
}

impl ClientSlot {
    pub(crate) fn new(client: ApiClient, policy: Option<ReconnectPolicy>) -> Self {
        Self {
            limits: client.limits(),
            current: RwLock::new((0, client)),
            reconnect_gate: Mutex::new(ReconnectCooldown::default()),
            policy: policy.unwrap_or_default(),
            failure_cooldown: RECONNECT_FAILURE_COOLDOWN,
        }
    }

    pub(crate) fn limits(&self) -> CliLimits {
        self.limits
    }

    async fn snapshot(&self) -> (u64, ApiClient) {
        let guard = self.current.read().await;
        (guard.0, guard.1.clone())
    }

    fn connector(&self, mode: ReconnectMode) -> Option<&Reconnector> {
        match mode {
            ReconnectMode::DiscoverOnly => self.policy.discover_only.as_ref(),
            ReconnectMode::EnsureRunning => self
                .policy
                .ensure_running
                .as_ref()
                .or(self.policy.discover_only.as_ref()),
        }
    }

    async fn reconnect_after(
        &self,
        failed_generation: u64,
        mode: ReconnectMode,
    ) -> Option<ApiClient> {
        let reconnect = self.connector(mode)?;
        let mut cooldown = self.reconnect_gate.lock().await;
        {
            let guard = self.current.read().await;
            if guard.0 > failed_generation {
                return Some(guard.1.clone());
            }
        }
        if let Some(failed_at) = cooldown.failed_at(mode) {
            if failed_at.elapsed() < self.failure_cooldown {
                return None;
            }
        }
        match reconnect().await {
            Ok(fresh) => {
                cooldown.clear();
                let mut guard = self.current.write().await;
                guard.0 = guard.0.saturating_add(1);
                guard.1 = fresh.clone();
                Some(fresh)
            }
            Err(_) => {
                cooldown.record_failure(mode, Instant::now());
                None
            }
        }
    }

    async fn call_with<T, F, Fut, P>(
        &self,
        mode: ReconnectMode,
        should_reconnect: P,
        mut op: F,
    ) -> Result<T, ApiClientError>
    where
        F: FnMut(ApiClient) -> Fut,
        Fut: Future<Output = Result<T, ApiClientError>>,
        P: Fn(&ApiClientError) -> bool,
    {
        let (generation, client) = self.snapshot().await;
        match op(client).await {
            Ok(value) => Ok(value),
            Err(error) if should_reconnect(&error) => {
                let Some(fresh) = self.reconnect_after(generation, mode).await else {
                    return Err(error);
                };
                op(fresh).await
            }
            Err(error) => Err(error),
        }
    }

    /// Execute `op` against the current client. Only if connecting fails with
    /// zero bytes sent (`TransportStage::Connect`), reconnect once and retry.
    pub(crate) async fn call<T, F, Fut>(&self, op: F) -> Result<T, ApiClientError>
    where
        F: FnMut(ApiClient) -> Fut,
        Fut: Future<Output = Result<T, ApiClientError>>,
    {
        self.call_with(ReconnectMode::EnsureRunning, is_connect_refused, op)
            .await
    }

    pub(crate) async fn send_wire<R: DeserializeOwned>(
        &self,
        request: &WireRequest,
    ) -> Result<R, ApiClientError> {
        self.call(|client| async move { client.send_wire(request).await })
            .await
    }

    pub(crate) async fn send_wire_empty(
        &self,
        request: &WireRequest,
    ) -> Result<(), ApiClientError> {
        self.call(|client| async move { client.send_wire_empty(request).await })
            .await
    }

    /// A read; one the service is too busy for is retried, never a write.
    pub(crate) async fn get_value(&self, request: &WireRequest) -> Result<Value, ApiClientError> {
        self.call(|client| async move { client.get_value(request).await })
            .await
    }

    pub(crate) async fn fork_session(
        &self,
        session: &SessionId,
    ) -> Result<SessionResponseDto, ApiClientError> {
        self.call(|client| async move { client.fork_session(session).await })
            .await
    }

    pub(crate) async fn select_session_mode(
        &self,
        session: &SessionId,
        mode: SessionMode,
    ) -> Result<(), ApiClientError> {
        self.call(|client| async move { client.select_session_mode(session, mode).await })
            .await
    }

    pub(crate) async fn interrupt(&self, session: &SessionId) -> Result<(), ApiClientError> {
        self.call(|client| async move { client.interrupt(session).await })
            .await
    }

    pub(crate) async fn stop_input(
        &self,
        session: &SessionId,
        input: &str,
    ) -> Result<(), ApiClientError> {
        self.call(|client| async move { client.stop_input(session, input).await })
            .await
    }

    /// Background window lease renewal only re-discovers a running service; it
    /// never restarts a service the user deliberately stopped.
    pub(crate) async fn session_window(
        &self,
        session: &SessionId,
    ) -> Result<AdvisoryStream, ApiClientError> {
        self.call_with(
            ReconnectMode::DiscoverOnly,
            is_connect_refused,
            |client| async move { client.session_window(session).await },
        )
        .await
    }

    pub(crate) async fn prompt_events(
        &self,
        session: &SessionId,
        input: &str,
    ) -> Result<AdvisoryStream, ApiClientError> {
        self.call(|client| async move { client.prompt_events(session, input).await })
            .await
    }

    /// Whether `session` runs a turn.
    pub(crate) async fn session_active(&self, session: &SessionId) -> Result<bool, ApiClientError> {
        Ok(self.running_turn(session).await?.is_some())
    }

    /// The turn `session` runs. One parked on a background command runs none:
    /// its prompt was answered. Pure read-only status probe: also
    /// reconnects when `send_wire_resilient` reports `TransportStalled` against
    /// a departed service.
    pub(crate) async fn running_turn(
        &self,
        session: &SessionId,
    ) -> Result<Option<SessionActivity>, ApiClientError> {
        let activity = self
            .call_with(
                ReconnectMode::EnsureRunning,
                is_read_transport_failure,
                |client| async move { client.session_activity(session).await },
            )
            .await?;
        Ok(activity.filter(|activity| !activity.parked))
    }
}

/// The request may have reached the service, but no answer said what it did.
pub(crate) fn unanswered(error: &ApiClientError) -> bool {
    matches!(
        error,
        ApiClientError::Transport(_)
            | ApiClientError::Local(_)
            | ApiClientError::TransportStalled { .. }
            | ApiClientError::EmbeddedServiceExited { .. }
    )
}

fn is_connect_refused(error: &ApiClientError) -> bool {
    matches!(error, ApiClientError::Transport(failure) if failure.is_connect())
}

fn is_read_transport_failure(error: &ApiClientError) -> bool {
    is_connect_refused(error) || matches!(error, ApiClientError::TransportStalled { .. })
}

#[cfg(test)]
#[path = "client_slot_tests.rs"]
mod tests;
