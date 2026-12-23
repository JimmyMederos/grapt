//! Fork requests use the existing bounded Session copy and commit owner.
use std::sync::Arc;

use grapt_api::wire::{SessionForkRequestDto, SessionLookupApplicationError, SessionResponseDto};
use grapt_types::{DeterministicAuthorities, SessionId};
use serde_json::Value;

use crate::application::ServerApplication;
use crate::read_refusal::log_unavailable;
use crate::wire_dto::invalid;

impl ServerApplication {
    pub(crate) fn fork_session_request(
        &self,
        parent: SessionId,
        request: SessionForkRequestDto,
    ) -> Result<SessionResponseDto, SessionLookupApplicationError> {
        crate::application::context::require_session(self, &parent)?;
        let value = serde_json::to_value(&request)
            .map_err(|error| SessionLookupApplicationError::InvalidRequest(invalid(error)))?;
        let through = value.get("throughSeq").and_then(Value::as_u64);
        let before = request
            .before_message_id()
            .as_present()
            .map(|id| id.as_inner().clone());
        if through.is_some() && before.is_some() {
            return Err(SessionLookupApplicationError::InvalidRequest(invalid(
                "Use throughSeq or beforeMessageID, not both.",
            )));
        }
        let (clock, ids) = (Arc::clone(&self.clock), Arc::clone(&self.ids));
        let (application, source) = (self.clone(), parent.clone());
        // The copy runs on the writer, never behind WAL readers or a worker.
        let forked = crate::application::read_projection::blocking(|| {
            self.inbox_gateway().exclusive_blocking(move |inbox| {
                let authorities = DeterministicAuthorities::new(&*clock, &*ids);
                let mut inbox_projector = grapt_session::inbox::InboxProjector;
                match (through, before) {
                    (_, Some(before)) => grapt_session::fork_session_before_prompt(
                        inbox.store_mut(),
                        &authorities,
                        &source,
                        &before,
                        &mut [&mut inbox_projector],
                    ),
                    (Some(seq), None) => grapt_session::fork_session_at_seq(
                        inbox.store_mut(),
                        &authorities,
                        &source,
                        grapt_types::EventSeq::new(seq),
                        &mut [&mut inbox_projector],
                    ),
                    (None, None) => grapt_session::fork_session(
                        inbox.store_mut(),
                        &authorities,
                        &source,
                        &mut [&mut inbox_projector],
                    ),
                }
                .map_err(refusal)
                .and_then(|forked| {
                    // Project the answer in the same job: a committed fork is
                    // never answered with a later queue refusal.
                    application
                        .committed_session(inbox, &forked.session)
                        .map_err(|error| {
                            SessionLookupApplicationError::InvalidRequest(invalid(error))
                        })
                })
            })
        })
        .map_err(|error| {
            if error.nothing_committed() {
                log_unavailable("session fork", &error);
                SessionLookupApplicationError::Unavailable
            } else {
                SessionLookupApplicationError::InvalidRequest(invalid(format!(
                    "The fork's outcome is unknown ({error}); list sessions before retrying."
                )))
            }
        })??;
        self.remember_launch(&forked.record);
        forked
            .response()
            .map_err(SessionLookupApplicationError::InvalidRequest)
    }
}

/// A copy refused because another connection held the database lock rolled
/// back whole: it is retryable. Every other refusal is about the request.
fn refusal(error: grapt_session::SessionLifecycleError) -> SessionLookupApplicationError {
    use grapt_session::SessionLifecycleError as Lifecycle;
    let sqlite = match &error {
        Lifecycle::Read(error) | Lifecycle::Write(grapt_store::WriteError::Sqlite(error)) => {
            error.sqlite_error_code()
        }
        _ => None,
    };
    match sqlite {
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
            log_unavailable("session fork", &error);
            SessionLookupApplicationError::Unavailable
        }
        _ => SessionLookupApplicationError::InvalidRequest(invalid(error)),
    }
}
