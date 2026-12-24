//! The MCP servers an ACP client gives each Session it attaches.
//!
//! An attach names the whole set, so the service is always sent the whole set:
//! a server an earlier attach added and this one omits ends with it.
use grapt_client::api::route;
use grapt_client::contract::{McpOperation, Operation};
use grapt_types::SessionId;
use serde_json::json;

use super::events::remote;
use super::session_state::{HeldMcp, McpRegistration};
use super::turns::Turn;
use super::{AcpService, RpcFault};

impl AcpService {
    /// Make `servers` exactly what the service runs for `session`, and no other
    /// in its folder: whatever an earlier attach added beside them ends.
    async fn replace_mcp(
        &self,
        session: &SessionId,
        servers: &[McpRegistration],
        confirmed: &mut Option<Vec<McpRegistration>>,
    ) -> Result<(), crate::ApiClientError> {
        let named = |server: &McpRegistration| json!({"name":server.name,"config":server.config});
        let body = json!({"servers":servers.iter().map(named).collect::<Vec<_>>()});
        let request = route::to(Operation::Mcp(McpOperation::Replace), None)?
            .with_query("session", session.as_str());
        let request = route::json(request, &body)?;
        // Until it is answered, and after a refusal, nothing is certain.
        *confirmed = None;
        self.client().send_wire_empty(&request).await?;
        *confirmed = Some(servers.to_vec());
        Ok(())
    }

    /// Give `state` the servers its attach names. The service applies them
    /// together or not at all; when it never answered, what this connection
    /// asked for before is asked for again. The caller holds what it returns
    /// until `servers` are published: a prompt between the two would send the
    /// set of the attach before this one again.
    pub(super) async fn attach_mcp(
        &self,
        session: &SessionId,
        servers: &[McpRegistration],
    ) -> Result<HeldMcp, RpcFault> {
        let slot = self.registered_mcp.confirmed(session).await;
        let mut confirmed = slot.lock_owned().await;
        let replaced = self.replace_mcp(session, servers, &mut confirmed).await;
        if let Err(error) = replaced {
            if super::client_slot::unanswered(&error) {
                self.restore_mcp(session, &mut confirmed).await;
            }
            return Err(remote(error));
        }
        Ok(confirmed)
    }

    /// Undo a failed attach's servers: back to what this connection's published
    /// attach asked for, or to none.
    pub(super) async fn restore_mcp(&self, session: &SessionId, confirmed: &mut HeldMcp) {
        let published = self.sessions.lock().await.get(session).cloned();
        let servers = published.map(|state| state.mcp).unwrap_or_default();
        let restored = self.replace_mcp(session, &servers, confirmed).await;
        if let (Err(error), Ok(peer)) = (restored, self.peer()) {
            peer.diagnostic(format!(
                "MCP servers of session {session} were not restored: {}",
                remote(error).message
            ));
        }
    }

    /// Give `session` its latest attach's servers again before `turn` prompts,
    /// if a lost window made the service forget them; false when the client
    /// cancels the turn first. The prompt already holds the window by then, so
    /// nothing ends them behind it.
    pub(super) async fn ensure_mcp(
        &self,
        session: &SessionId,
        turn: &Turn,
    ) -> Result<bool, RpcFault> {
        let ensure = async {
            let slot = self.registered_mcp.confirmed(session).await;
            let mut confirmed = slot.lock().await;
            // Read last: an attach may have changed them since this prompt was
            // admitted, and one still sending holds the slot.
            let servers = self.require_session(session).await?.mcp;
            let held = match confirmed.as_ref() {
                Some(confirmed) => *confirmed == servers,
                None => servers.is_empty(),
            };
            if held {
                return Ok(());
            }
            let sent = self.replace_mcp(session, &servers, &mut confirmed).await;
            sent.map_err(remote)
        };
        tokio::select! {
            biased;
            () = turn.cancel_signal() => Ok(false),
            ensured = ensure => ensured.map(|()| true),
        }
    }
}
