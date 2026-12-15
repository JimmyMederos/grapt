//! MCP server catalog, watch list, auth flow, and content request state.

use super::{catalogs, mcp_auth, prepared};
use crate::contract::Operation;
use crate::wire::{FormLocation, McpServerRow, SessionWireId};

/// Owned MCP subsystem state for the selected project and session.
#[derive(Debug, Default)]
pub(super) struct McpState {
    pub(super) servers: Vec<McpServerRow>,
    pub(super) watches: Vec<grapt_api::wire::McpResourceWatchDto>,
    watch_owner: Option<(Option<SessionWireId>, FormLocation)>,
    refusal: Option<String>,
    pub(super) login: Option<mcp_auth::PendingLogin>,
    pub(super) approval: Option<mcp_auth::PendingApproval>,
    pub(super) auth: Option<mcp_auth::InFlight>,
    pub(super) content: Option<(Operation, Box<prepared::Content>)>,
    pub(super) read: Option<catalogs::McpRead>,
}

impl McpState {
    /// Reset location-scoped MCP rows, refusal text, and pending auth prompts
    /// when switching to a different project or worktree.
    pub(super) fn clear_for_location_switch(&mut self) {
        self.servers.clear();
        self.refusal = None;
        self.login = None;
        self.approval = None;
    }

    /// Rebind resource watches to `owner`, clearing stale rows if the owner
    /// changed or `force_clear` is requested.
    pub(super) fn rebind_watch_owner(
        &mut self,
        owner: (Option<SessionWireId>, FormLocation),
        force_clear: bool,
    ) {
        if self.watch_owner.as_ref() != Some(&owner) || force_clear {
            self.watches.clear();
        }
        self.watch_owner = Some(owner);
    }

    /// Whether the currently retained watches belong to `(selected, location)`.
    pub(super) fn watch_owner_matches(
        &self,
        selected: &Option<SessionWireId>,
        location: Option<&FormLocation>,
    ) -> bool {
        self.watch_owner
            .as_ref()
            .is_some_and(|(session, loc)| session == selected && Some(loc) == location)
    }

    /// The active MCP config refusal or inspection error message, if any.
    pub(super) fn refusal(&self) -> Option<&str> {
        self.refusal.as_deref()
    }

    /// Record a refusal or inspection error message for the MCP pane.
    pub(super) fn set_refusal(&mut self, message: impl Into<String>) {
        self.refusal = Some(message.into());
    }

    /// Clear any active MCP refusal message.
    pub(super) fn clear_refusal(&mut self) {
        self.refusal = None;
    }
}
