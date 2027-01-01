//! ACP 1.2.1 JSON-RPC adapter over the ordinary versioned product API.
//!
//! This module owns connection-local protocol state only. Durable sessions,
//! events, permissions, forms, configuration, and execution remain owned by
//! the existing product and are reached through [`ApiClient`].

mod backfill;
mod catalog;
mod client_slot;
mod content;
mod delivery;
mod diagnostics;
mod door;
mod door_call;
mod events;
mod peer;
mod prompt_rows {
    //! History observed for one ACP prompt.
    use serde_json::Value;

    /// This prompt's history rows, or its not-run-yet notice when it is queued.
    pub(super) enum PromptRows {
        /// Its own rows, newest first, and whether a later user input
        /// followed it (whose rows are not its own).
        Rows(Vec<Value>, Option<Option<String>>),
        Queued(String, String),
    }
}
mod replay;
mod service;
mod session;
mod session_mcp;
mod session_params;
mod session_state;
mod timing;
mod tool_output;
mod transport;
mod turns;
mod window;
mod wire;

use crate::{ApiClient, CliLimits};
use tokio::io::{AsyncRead, AsyncWrite};

pub(crate) use client_slot::{ReconnectPolicy, Reconnector};
pub use peer::AcpConnectionError;
pub(crate) use service::AcpService;
pub use wire::{FrameRead, FrameReader, Inbound, RpcFault, RpcId, ACP_PROTOCOL_VERSION};

pub async fn serve_acp<R, W, E>(
    client: ApiClient,
    input: R,
    output: W,
    diagnostics: E,
    limits: CliLimits,
) -> Result<(), AcpConnectionError>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
    E: AsyncWrite + Unpin + Send + 'static,
{
    serve_acp_with_reconnect(client, input, output, diagnostics, limits, None).await
}

pub(crate) async fn serve_acp_with_reconnect<R, W, E>(
    client: ApiClient,
    input: R,
    output: W,
    diagnostics: E,
    limits: CliLimits,
    reconnect: Option<ReconnectPolicy>,
) -> Result<(), AcpConnectionError>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
    E: AsyncWrite + Unpin + Send + 'static,
{
    let service = AcpService::new(client, limits.values().acp_inflight, reconnect);
    service.follow_woken_turns();
    transport::run_connection(service, input, output, diagnostics, limits).await
}
