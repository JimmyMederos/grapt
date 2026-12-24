//! Pending permission asks, session and location forms, and sandbox grants.

use super::{grants, location_forms, GrantError, PermissionAsk};
use crate::wire::{FormLocation, FormRow, FormWireId, PermissionWireId, SessionWireId};
use grapt_api::wire::SandboxGrantDto;
use std::collections::BTreeSet;
use std::sync::Arc;

/// Authority surfaces cached for the selected session and location.
#[derive(Debug, Default)]
pub(super) struct AuthorityState {
    permissions: Vec<PermissionAsk>,
    forms: Vec<FormRow>,
    location_forms: location_forms::Retained,
    grants: grants::State,
}

impl AuthorityState {
    /// Currently visible permission asks.
    pub(super) fn permissions(&self) -> &[PermissionAsk] {
        &self.permissions
    }

    /// Clone all permission asks belonging to sessions other than `session`.
    pub(super) fn permissions_excluding(&self, session: &SessionWireId) -> Vec<PermissionAsk> {
        self.permissions
            .iter()
            .filter(|ask| &ask.session_id != session)
            .cloned()
            .collect()
    }

    /// Publish a bounded permission ask snapshot.
    pub(super) fn set_permissions(&mut self, asks: Vec<PermissionAsk>) {
        self.permissions = asks;
    }

    /// Drop a single permission ask once its settlement is acknowledged.
    pub(super) fn settle_permission(
        &mut self,
        session: &SessionWireId,
        request_id: &PermissionWireId,
    ) {
        self.permissions
            .retain(|ask| !(&ask.session_id == session && &ask.request_id == request_id));
    }

    /// Remove permission asks belonging to a deleted session.
    pub(super) fn forget_session(&mut self, session: &SessionWireId) {
        self.permissions.retain(|ask| &ask.session_id != session);
    }

    /// Pending forms for the selected session.
    pub(super) fn forms(&self) -> &[FormRow] {
        &self.forms
    }

    /// Clear forms scoped to the selected session.
    pub(super) fn clear_session_forms(&mut self) {
        self.forms.clear();
    }

    /// Replace the selected session's forms, enforcing `max_retained`.
    pub(super) fn set_session_forms(&mut self, forms: Vec<FormRow>, max_retained: usize) {
        self.forms = forms.into_iter().take(max_retained).collect();
    }

    /// Pending location-scoped forms matching `location`.
    pub(super) fn location_forms(&self, location: Option<&FormLocation>) -> &[FormRow] {
        self.location_forms.at(location)
    }

    /// Clear location-scoped forms on location switch or unset location.
    pub(super) fn clear_location_forms(&mut self) {
        self.location_forms.clear();
    }

    /// Install a validated location form snapshot, filtering session-owned rows
    /// and enforcing `max_retained`.
    pub(super) fn set_location_forms(
        &mut self,
        location: FormLocation,
        rows: Vec<FormRow>,
        max_retained: usize,
    ) {
        self.location_forms.set(location, rows, max_retained);
    }

    /// Remove a settled location form before the next re-read.
    pub(super) fn settle_location_form(&mut self, form: &FormWireId) {
        self.location_forms.settle(form);
    }

    /// Every form now listed at the selected location or for its Session.
    pub(super) fn open_forms(&self, location: Option<&FormLocation>) -> BTreeSet<FormWireId> {
        let rows = self.location_forms.at(location).iter().chain(&self.forms);
        rows.map(|row| row.id.clone()).collect()
    }

    /// Whether a newly raised startup MCP form is waiting for human input at
    /// `location`, or in the selected session when the server is its own.
    pub(super) fn location_startup_wait(
        &self,
        location: &FormLocation,
        existing: &BTreeSet<FormWireId>,
    ) -> bool {
        // A Session's form leaves the list as soon as its wait ends.
        self.location_forms.startup_wait(location, existing)
            || self.forms.iter().any(|row| {
                !existing.contains(&row.id) && location_forms::raised_at_startup(&row.metadata)
            })
    }

    /// Cached sandbox grants for `selected`, if the cache belongs to that session.
    pub(super) fn grants_for(
        &self,
        selected: Option<&SessionWireId>,
    ) -> Result<Option<&[SandboxGrantDto]>, Arc<GrantError>> {
        self.grants.for_session(selected)
    }

    /// Record the sandbox grant read outcome for `session`.
    pub(super) fn set_grants(
        &mut self,
        session: SessionWireId,
        rows: Result<Vec<SandboxGrantDto>, Arc<GrantError>>,
    ) -> Result<(), Arc<GrantError>> {
        self.grants.set(session, rows)
    }
}
