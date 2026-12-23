//! Naming follows successful admission; it never changes admission's outcome.
//! A live catalog hint follows each committed title change.
use grapt_api::wire::{NoContent, SessionLookupApplicationError};
use grapt_session::title::{name_from_first_prompt, rename_session, TitleError};
use grapt_session::SessionStoreError;
use grapt_types::{ClockAuthority, DeterministicAuthorities, IdAuthority, SessionId};
use std::sync::Arc;

use super::{read_projection, ServerApplication};
use crate::wire_dto::{invalid, not_found};

pub(crate) fn automatic(application: &ServerApplication, session: &SessionId) {
    let (clock, ids) = (Arc::clone(&application.clock), Arc::clone(&application.ids));
    let owner = session.clone();
    let result = read_projection::blocking(|| {
        application
            .inbox_gateway()
            .exclusive_blocking(move |inbox| {
                let authorities = DeterministicAuthorities::new(&*clock, &*ids);
                name_from_first_prompt(inbox.store_mut(), &authorities, &owner)
                    .map_err(|error| error.to_string())
            })
    })
    .map_err(|error| error.to_string())
    .and_then(|named| named);
    match result {
        Ok(Some(_)) => announce(application, session),
        Ok(None) => {}
        Err(error) => {
            // The prompt is already admitted; its independent name can retry.
            let reason: String = error.chars().take(512).collect();
            crate::diagnostics::report(format!(
                "session {session}: admitted prompt title could not be saved: {reason}"
            ));
        }
    }
}

pub(crate) fn manual(
    application: &ServerApplication,
    session: SessionId,
    request: grapt_api::wire::SessionRenameRequestDto,
) -> Result<NoContent, SessionLookupApplicationError> {
    let (clock, ids) = (Arc::clone(&application.clock), Arc::clone(&application.ids));
    let owner = session.clone();
    let title = request.title().get().as_str().to_owned();
    let changed = read_projection::blocking(|| {
        application
            .inbox_gateway()
            .exclusive_blocking(move |inbox| {
                let authorities = DeterministicAuthorities::new(&*clock, &*ids);
                rename_session(inbox.store_mut(), &authorities, &owner, &title).map_err(|error| {
                    match error {
                        TitleError::Read(SessionStoreError::Unknown { .. }) => {
                            SessionLookupApplicationError::SessionNotFound(not_found(&owner))
                        }
                        other => SessionLookupApplicationError::InvalidRequest(invalid(other)),
                    }
                })
            })
    })
    .map_err(|error| {
        if error.nothing_committed() {
            crate::read_refusal::log_unavailable(format_args!("session {session} title"), &error);
            SessionLookupApplicationError::Unavailable
        } else {
            SessionLookupApplicationError::InvalidRequest(invalid(format!(
                "{error}; the title may be saved, reload the Session before retrying"
            )))
        }
    })??;
    if changed.is_some() {
        announce(application, &session);
    }
    Ok(NoContent)
}

#[derive(Debug, thiserror::Error)]
enum TitleNoticeError {
    #[error("title notice identity was refused")]
    EventId,
    #[error("title notice Session identity was refused")]
    SessionId,
    #[error("{0}")]
    Timestamp(&'static str),
    #[error("{0}")]
    Publish(#[from] grapt_api::wire::SseError),
}

fn announce(application: &ServerApplication, session: &SessionId) {
    use grapt_api::wire::{DogfoodEvent, FiniteF64, LiveEvent, SessionTitleChangedData, WireId};
    let published = (|| -> Result<(), TitleNoticeError> {
        let id = WireId::parse(format!("evt_{}", application.ids.mint().as_str()))
            .ok_or(TitleNoticeError::EventId)?;
        let session_id =
            WireId::parse(session.as_str().to_owned()).ok_or(TitleNoticeError::SessionId)?;
        let created = FiniteF64::try_new(application.clock.now().as_millis() as f64)
            .map_err(TitleNoticeError::Timestamp)?;
        let event = DogfoodEvent::SessionTitleChanged(LiveEvent::new(
            id,
            created,
            SessionTitleChangedData { session_id },
        ));
        application.hub.publish(&event)?;
        Ok(())
    })();
    // The write succeeded. A missed advisory must never invite a write retry.
    if let Err(error) = published {
        crate::diagnostics::report(format!(
            "session {session}: title saved but refresh notice unavailable: {error}"
        ));
    }
}
