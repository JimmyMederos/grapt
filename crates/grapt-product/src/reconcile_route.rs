//! `/reconcile`: what process loss left running is recorded as unknown.
//!
//! A restart records the runs a crash interrupted before admitting work (see
//! `startup_recovery`). A nested start still without a terminal blocks every
//! prompt, rewind and undo, and names this route as the way out. The Session must be idle, so nothing can
//! still be running it; each orphan then gains exactly an unknown-effect
//! terminal through the runtime's reconciliation owner, and the model is warned
//! about it by the ordinary unknown-effect notice.

use std::sync::Arc;

use grapt_api::wire::{
    SessionLookupApplicationError, SessionReconcileApplicationError as Error,
    SessionReconcileResponseDto,
};
use grapt_types::SessionId;
use serde_json::json;

use crate::application::{context, read_projection, ServerApplication};
use crate::continuation;
use crate::wire_dto::{conflict, decode, invalid, unknown};

impl ServerApplication {
    pub(crate) fn reconcile(
        &self,
        session: SessionId,
    ) -> Result<SessionReconcileResponseDto, Error> {
        context::require_session(self, &session).map_err(|error| match error {
            SessionLookupApplicationError::Unavailable => Error::InvalidRequest(invalid(
                "History is temporarily unavailable; retry the request",
            )),
            SessionLookupApplicationError::SessionNotFound(value) => Error::SessionNotFound(value),
            SessionLookupApplicationError::InvalidRequest(value) => Error::InvalidRequest(value),
        })?;
        // The same slot excludes admitted and active owners in both backends.
        // It is acquired before the inbox, and no guard crosses an await.
        let _idle = self
            .coordination
            .wake_slots
            .reserve_idle(&session)
            .map_err(|error| Error::Conflict(conflict(error)))?;
        self.ensure_session_writer(&session)
            .map_err(|error| Error::Conflict(conflict(error)))?;
        let (owner, root) = (session.clone(), self.service_root.clone());
        let (ids, clock) = (Arc::clone(&self.ids), Arc::clone(&self.clock));
        // Recovery runs on the writer: it must not wait behind WAL readers.
        let orphans = read_projection::blocking(|| {
            self.inbox_gateway().exclusive_blocking(move |inbox| {
                let orphans = continuation::orphaned_nested(inbox.store(), &owner)
                    .map_err(|error| Error::Conflict(conflict(error)))?;
                let artifacts = if orphans.is_empty() {
                    None
                } else {
                    match crate::production_backing::open_artifacts(&root) {
                        Ok(store) => Some(store),
                        Err(error) => {
                            grapt_extensions::server_log::warn(format_args!(
                                "reconcile warning reason=artifact-store-unavailable detail=session {owner}: {error}"
                            ));
                            None
                        }
                    }
                };
                grapt_runtime::reconcile_orphaned_nested_with_artifacts(
                    inbox.store_mut(),
                    &owner,
                    &orphans,
                    &crate::production_backing::RuntimeEventIds(ids),
                    &crate::production_backing::RuntimeClock(clock),
                    artifacts.as_ref(),
                )
                .map_err(|error| Error::Unknown(unknown(error)))?;
                Ok::<_, Error>(orphans)
            })
        })
        .map_err(|error| {
            if error.nothing_committed() {
                Error::Conflict(conflict(format!("{error}; retry the request")))
            } else {
                Error::Unknown(unknown(format!("{error}; reload history before retrying")))
            }
        })??;
        if !orphans.is_empty() {
            self.hub.invalidate_session_because(
                &session,
                "lost tool runs reconciled; reload durable history",
            );
        }
        decode(json!({"data":{"sessionID":session.as_str(),"reconciled":orphans.len()}}))
            .map_err(|error| Error::Unknown(unknown(error)))
    }
}
