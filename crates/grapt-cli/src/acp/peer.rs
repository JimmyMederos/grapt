//! Bounded ACP output and client request correlation.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot, Mutex};

use super::wire::{Frame, RpcFault, RpcId};

pub(super) const WRITE_ALLOWANCE: Duration = Duration::from_secs(30);
const CLIENT_REPLY_ALLOWANCE: Duration = Duration::from_secs(1_800);

#[derive(Debug, Error)]
pub enum AcpConnectionError {
    #[error("ACP stdin read failed: {0:?}")]
    Read(std::io::ErrorKind),
    #[error("ACP stdout write failed: {0:?}")]
    Write(std::io::ErrorKind),
    #[error("ACP output blocked beyond a finite allowance")]
    WriteTimeout,
    #[error("ACP response frame exceeded its finite {maximum}-byte bound")]
    OutputFrameTooLarge { maximum: usize },
    #[error("ACP bounded output queue closed")]
    OutputClosed,
    #[error("ACP client request id space is exhausted")]
    RequestIdExhausted,
    #[error("ACP client response exceeded its finite allowance")]
    ClientResponseTimeout,
    #[error("ACP request task failed")]
    Task,
}

pub(super) enum Outbound {
    Message {
        value: Frame,
        settled: oneshot::Sender<Result<(), AcpConnectionError>>,
        timing: Option<grapt_types::timing::TimingContext>,
    },
    Diagnostic(String),
}

/// Room for one message in the output queue.
pub(super) struct Slot<'a>(mpsc::Permit<'a, Outbound>);

impl Slot<'_> {
    /// Queue `value` when first polled, then wait until it is written. A
    /// caller dropped after that poll has sent it all the same.
    async fn send(
        self,
        value: Frame,
        timing: Option<grapt_types::timing::TimingContext>,
    ) -> Result<(), AcpConnectionError> {
        let (settled, received) = oneshot::channel();
        self.0.send(Outbound::Message {
            value,
            settled,
            timing,
        });
        received
            .await
            .map_err(|_| AcpConnectionError::OutputClosed)?
    }

    pub(super) async fn notify(
        self,
        method: &'static str,
        params: Value,
    ) -> Result<(), AcpConnectionError> {
        self.send(notification(method, params).into(), None).await
    }
}

fn notification(method: &'static str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

type PendingReplies = Arc<Mutex<BTreeMap<RpcId, oneshot::Sender<Result<Value, RpcFault>>>>>;

#[derive(Clone)]
pub(crate) struct Peer {
    output: mpsc::Sender<Outbound>,
    pending: PendingReplies,
    next_id: Arc<AtomicU64>,
    frame_bytes: usize,
}

impl core::fmt::Debug for Peer {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("Peer")
            .field("next_id", &self.next_id.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl Peer {
    pub(super) fn new(output: mpsc::Sender<Outbound>, frame_bytes: usize) -> Self {
        Self {
            output,
            pending: Arc::new(Mutex::new(BTreeMap::new())),
            next_id: Arc::new(AtomicU64::new(0)),
            frame_bytes,
        }
    }

    pub(crate) fn frame_limit(&self) -> usize {
        self.frame_bytes
    }

    pub(super) async fn message(&self, value: impl Into<Frame>) -> Result<(), AcpConnectionError> {
        self.message_with_timing(value, None).await
    }

    pub(super) async fn message_with_timing(
        &self,
        value: impl Into<Frame>,
        timing: Option<grapt_types::timing::TimingContext>,
    ) -> Result<(), AcpConnectionError> {
        let enqueue = timing
            .as_ref()
            .map(|context| context.span(grapt_types::timing::TimingStage::AcpEnqueue));
        let slot = self.reserve().await?;
        drop(enqueue);
        slot.send(value.into(), timing).await
    }

    /// Wait for room in the output queue. A caller dropped while it waits has
    /// sent nothing.
    pub(super) async fn reserve(&self) -> Result<Slot<'_>, AcpConnectionError> {
        tokio::time::timeout(WRITE_ALLOWANCE, self.output.reserve())
            .await
            .map_err(|_| AcpConnectionError::WriteTimeout)?
            .map(Slot)
            .map_err(|_| AcpConnectionError::OutputClosed)
    }

    pub(crate) fn diagnostic(&self, message: impl Into<String>) {
        let _queued = self.output.try_send(Outbound::Diagnostic(message.into()));
    }

    pub(crate) async fn notification(
        &self,
        method: &'static str,
        params: Value,
    ) -> Result<(), AcpConnectionError> {
        self.message(notification(method, params)).await
    }

    pub(crate) async fn request(
        &self,
        method: &'static str,
        params: Value,
    ) -> Result<Value, RpcFault> {
        self.request_until(method, params, std::future::pending())
            .await
            .unwrap_or_else(|| Err(RpcFault::internal("ACP client request was abandoned")))
    }

    /// A client request abandoned when `until` resolves first: its correlation
    /// is dropped, so a late reply is reported stale rather than delivered.
    /// `None` means `until` won.
    pub(super) async fn request_until(
        &self,
        method: &'static str,
        params: Value,
        until: impl std::future::Future<Output = ()>,
    ) -> Option<Result<Value, RpcFault>> {
        let ordinal = self
            .next_id
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                value.checked_add(1)
            })
            .map_err(|_| RpcFault::internal("ACP client request id space exhausted"));
        let ordinal = match ordinal {
            Ok(ordinal) => ordinal,
            Err(fault) => return Some(Err(fault)),
        };
        let id = RpcId::String(format!("grapt-{}", ordinal.saturating_add(1)));
        let (reply, received) = oneshot::channel();
        // Closing a Session can drop a prompt in the middle of a client
        // callback. Never accumulate abandoned reply slots across attachments.
        let collision = {
            let mut pending = self.pending.lock().await;
            pending.retain(|_, waiter| !waiter.is_closed());
            pending.insert(id.clone(), reply).is_some()
        };
        if collision {
            return Some(Err(RpcFault::internal("ACP client request id collision")));
        }
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(error) = self.message(message).await {
            self.pending.lock().await.remove(&id);
            return Some(Err(RpcFault::internal(format!(
                "ACP client request was not sent: {error}"
            ))));
        }
        let outcome = tokio::select! {
            replied = tokio::time::timeout(CLIENT_REPLY_ALLOWANCE, received) => Some(replied),
            () = until => None,
        };
        match outcome {
            Some(Ok(Ok(result))) => Some(result),
            Some(Ok(Err(_))) => Some(Err(RpcFault::internal(
                "ACP client response channel closed",
            ))),
            Some(Err(_)) => {
                self.pending.lock().await.remove(&id);
                Some(Err(RpcFault::internal("ACP client response timed out")))
            }
            None => {
                self.pending.lock().await.remove(&id);
                None
            }
        }
    }

    pub(super) async fn response(&self, id: &RpcId, result: Result<Value, RpcFault>) -> bool {
        self.pending
            .lock()
            .await
            .remove(id)
            .is_some_and(|waiter| waiter.send(result).is_ok())
    }

    pub(super) async fn drain(&self) {
        let waiters = core::mem::take(&mut *self.pending.lock().await);
        for (_, waiter) in waiters {
            let _sent = waiter.send(Err(RpcFault::internal("ACP connection closed")));
        }
    }
}
