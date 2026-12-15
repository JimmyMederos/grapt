//! Workspace-level account status, git diff, and device usage summary caches.

use super::ClientError;
use crate::wire::{UsageDays, WorkspaceDiff};

/// Cached workspace status, diff, and usage snapshots for [`super::Client`].
#[derive(Debug)]
pub(super) struct WorkspaceState {
    status_account: Result<Option<String>, ClientError>,
    workspace_diff: Result<Option<WorkspaceDiff>, ClientError>,
    usage_days: Option<Result<UsageDays, ClientError>>,
}

impl Default for WorkspaceState {
    fn default() -> Self {
        Self {
            status_account: Ok(None),
            workspace_diff: Ok(None),
            usage_days: None,
        }
    }
}

impl WorkspaceState {
    /// Clear location-scoped account and workspace diff caches on location switch.
    pub(super) fn clear_for_location_switch(&mut self) {
        self.status_account = Ok(None);
        self.workspace_diff = Ok(None);
    }

    pub(super) fn status_account(&self) -> Result<Option<&str>, &ClientError> {
        self.status_account.as_ref().map(Option::as_deref)
    }

    pub(super) fn set_status_account(&mut self, value: Result<Option<String>, ClientError>) {
        self.status_account = value;
    }

    pub(super) fn workspace_diff(&self) -> Result<Option<&WorkspaceDiff>, &ClientError> {
        self.workspace_diff.as_ref().map(Option::as_ref)
    }

    pub(super) fn set_workspace_diff(&mut self, value: Result<Option<WorkspaceDiff>, ClientError>) {
        self.workspace_diff = value;
    }

    pub(super) fn usage_days(&self) -> Option<Result<&UsageDays, &ClientError>> {
        self.usage_days.as_ref().map(Result::as_ref)
    }

    pub(super) fn set_usage_days(&mut self, value: Result<UsageDays, ClientError>) {
        self.usage_days = Some(value);
    }
}
