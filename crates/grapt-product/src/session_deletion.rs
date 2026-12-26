//! Deleting a Session: stop its work, erase it, then finish what that owes.
use grapt_api::wire::{NoContent, SessionLookupApplicationError};
use grapt_types::{DeterministicAuthorities, SessionId};
use std::time::Duration;

use crate::application::context::{refused, remove_session, stored_record};
use crate::application::ServerApplication;
use crate::tools::coding::checkpoints::receipts;
use crate::writer_refusal::lookup_refusal;

/// How long a deletion waits for the Session's interrupted work to settle.
const SETTLE_TRIES: u32 = 100;
const SETTLE_STEP: Duration = Duration::from_millis(100);

/// Delete the session and erase its history, then release its process-private
/// resources. A turn still running, its own or a subagent's, would write after
/// the erasure, so each is interrupted first and the deletion waits for them.
pub(crate) fn delete_session(
    application: &ServerApplication,
    session: SessionId,
    if_unmodified: bool,
) -> Result<NoContent, SessionLookupApplicationError> {
    stored_record(application, &session)?;
    let deleted = if if_unmodified {
        erase(application, &session, true).and_then(|erased| erased.map_err(refused))
    } else {
        erase_settled(application, &session)
    };
    // Another request may have deleted it meanwhile, whatever that broke here.
    deleted.map_err(|error| match stored_record(application, &session) {
        Err(gone @ SessionLookupApplicationError::SessionNotFound(_)) => gone,
        Ok(_) | Err(_) => error,
    })?;
    application.executor.close_terminals(&session);
    remove_session(application, &session);
    application.finish_erasure();
    Ok(NoContent)
}

/// Interrupt the Session's work until it settles, then erase the Session.
fn erase_settled(
    application: &ServerApplication,
    session: &SessionId,
) -> Result<(), SessionLookupApplicationError> {
    let mut tries = 0;
    loop {
        application
            .executor
            .interrupt(session, None)
            .map_err(refused)?;
        application.executor.close_terminals(session);
        // A command left running answers to the Session, whose turn is over.
        application.coordination.parked_shells.abandon(session);
        application.executor.cancel_processes(session);
        let busy = match erase(application, session, false)? {
            Ok(()) => return Ok(()),
            Err(busy) => busy,
        };
        if tries == SETTLE_TRIES {
            return Err(refused(format!(
                "The session is still stopping and was not deleted; try again in a few seconds ({busy})."
            )));
        }
        if let Busy::Subagents(runs) = busy {
            for (parent, child) in runs {
                // One that settled meanwhile has nothing left to interrupt,
                // and one that will not stop keeps the Session busy.
                if crate::subagent::interrupt_target_context(application, &parent, &child).is_ok() {
                    let _settled = application.executor.interrupt(&child, None);
                }
            }
            application.coordination.notify_activity();
        }
        tries += 1;
        std::thread::sleep(SETTLE_STEP);
    }
}

/// Why a Session cannot be erased yet.
#[derive(Debug, thiserror::Error)]
enum Busy {
    #[error(transparent)]
    Admitted(#[from] grapt_engine::wake_custody::IdleReservationError),
    #[error("Session is active")]
    Running,
    #[error("a command is still running")]
    Command,
    #[error("a command is not confirmed stopped; restart Grapt if it stays so")]
    Unconfirmed,
    /// Each run's parent and child.
    #[error("a subagent is still running")]
    Subagents(Vec<(SessionId, SessionId)>),
}

/// One attempt to erase an idle Session.
fn erase(
    application: &ServerApplication,
    session: &SessionId,
    if_unmodified: bool,
) -> Result<Result<(), Busy>, SessionLookupApplicationError> {
    let app = application.clone();
    let target = session.clone();
    application
        .control_gateway()
        .exclusive_blocking(move |inbox| {
            let authorities = DeterministicAuthorities::new(&*app.clock, &*app.ids);
            let _idle = match app.coordination.wake_slots.reserve_idle(&target) {
                Ok(idle) => idle,
                Err(busy) => return Ok(Err(busy.into())),
            };
            let active = app.executor.active_executions();
            if active.iter().any(|(id, _)| id == &target) {
                return Ok(Err(Busy::Running));
            }
            if app.executor.command_running(&target) {
                return Ok(Err(Busy::Command));
            }
            if !app.executor.commands_over(&target) {
                return Ok(Err(Busy::Unconfirmed));
            }
            let runs = grapt_session::subagent::service::unsettled_on(inbox.store(), &target)
                .map_err(refused)?;
            if !runs.is_empty() {
                return Ok(Err(Busy::Subagents(runs)));
            }
            let artifacts = app.executor.artifacts();
            if !if_unmodified {
                let derived =
                    receipts::derived(inbox.store(), artifacts, &target).map_err(refused)?;
                return grapt_session::delete_session(
                    inbox.store_mut(),
                    artifacts,
                    &authorities,
                    &target,
                    derived,
                )
                .map(|_| Ok(()))
                .map_err(refused);
            }
            let _unwatched = app
                .hub
                .windows()
                .reserve_unwatched(&target)
                .ok_or_else(|| refused("Session has an attached window"))?;
            grapt_session::delete_unmodified_session(
                inbox.store_mut(),
                artifacts,
                &authorities,
                &target,
            )
            .map(|_| Ok(()))
            .map_err(refused)
        })
        .map_err(lookup_refusal)?
}
