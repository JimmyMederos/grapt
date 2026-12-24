//! `v2.session.shell`: run a command a person typed in their Session's
//! directory, once, while no turn runs, and record it for the transcript and
//! the next turn: its start before it runs, and how it ended after.
use std::time::Duration;

use grapt_api::wire::{
    SessionLookupApplicationError, SessionShellApplicationError as Error, SessionShellRequestDto,
    WireId,
};
use grapt_api::SealedPrincipal;
use grapt_runtime::ToolCancellation;
use grapt_session::shell::{ShellRecordError, ShellResult, ShellStatus, MAX_COMMAND_BYTES};
use grapt_types::{
    AgentId, DeterministicAuthorities, EventId, IdAuthority, InterruptionSource, MessageId,
    SessionId,
};

use crate::application::{context, ServerApplication};
use crate::execution::user_shell_stopped;
use crate::execution_types::{UserShell, UserShellError};
use crate::wire_dto::{conflict, invalid, unknown};

/// How long a stopped command may take to be killed and reaped. A stop
/// waits at most 15 s for this Session's permits, which this run holds until
/// its end is recorded.
const STOP_SETTLE: Duration = Duration::from_secs(12);

/// How a run ended, for its answer.
enum Ended {
    Finished,
    Stopped,
    Refused(String),
    Lost(String),
}

impl ServerApplication {
    pub(crate) async fn run_user_shell(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<SessionId>,
        request: SessionShellRequestDto,
    ) -> Result<(), Error> {
        let session = session_id.into_inner();
        let command = request.command().get().as_str().to_owned();
        let event = request.id().as_value().map(|id| id.as_inner().clone());
        if command.trim().is_empty() || command.len() > MAX_COMMAND_BYTES {
            return Err(Error::InvalidRequest(invalid(
                "a shell command must be nonempty text of at most 16 KiB",
            )));
        }
        // The reservation excludes admitted and running turns, and any other
        // command, until this one's end is recorded.
        let app = self.clone();
        let guarded = session.clone();
        let (idle, agent) = tokio::task::spawn_blocking(move || {
            lookup(&app, &guarded)?;
            let idle = app
                .coordination
                .wake_slots
                .reserve_idle(&guarded)
                .map_err(|_| busy())?;
            app.ensure_session_writer(&guarded)
                .map_err(|error| Error::Conflict(conflict(error)))?;
            let record = app
                .get_record(&guarded)
                .map_err(|error| Error::Unknown(unknown(error)))?;
            let agent = AgentId::new(record.agent.unwrap_or_else(|| "default".to_owned()))
                .ok_or_else(|| Error::Unknown(unknown("Session agent identity is invalid")))?;
            Ok::<_, Error>((idle, agent))
        })
        .await
        .map_err(|error| Error::Unknown(unknown(error)))??;
        let message: MessageId = format!("msg_{}", self.ids.mint().as_str())
            .parse()
            .map_err(|_| Error::Unknown(unknown("shell row identity is invalid")))?;
        let shell = self
            .record_start(&session, &message, &command, event)
            .await?;
        // The running row is durable but not announced: invalidating would end
        // every live stream, and with them the approvers this command's
        // permission ask needs.
        // From here the run owns its end: a client that disconnects does not
        // cancel it, so the row it started is always ended.
        let app = self.clone();
        let run = tokio::spawn(async move {
            let (cancel, cancellation) = ToolCancellation::channel();
            let (outcome, stopped) = {
                let running = app.executor.user_shell(UserShell {
                    session: session.clone(),
                    message,
                    agent,
                    principal,
                    command,
                    cancellation,
                });
                tokio::pin!(running);
                tokio::select! {
                    outcome = &mut running => (Some(outcome), false),
                    () = idle.stopped() => {
                        // The run returns once the process group is reaped.
                        let _ = cancel.send(Some(InterruptionSource::User));
                        (tokio::time::timeout(STOP_SETTLE, &mut running).await.ok(), true)
                    }
                }
                // An unsettled run is dropped here, before its end is recorded.
            };
            let (result, ended) = settle(outcome, stopped);
            let recorded = app.record_end(&session, &shell, &result).await;
            drop(idle);
            // One that ended meanwhile may wake the Session now.
            app.coordination.parked_shells.nudge();
            app.hub.invalidate_session_because(
                &session,
                "shell command ended; reload durable history",
            );
            recorded.map(|()| ended)
        });
        match run
            .await
            .map_err(|error| Error::Unknown(unknown(error)))??
        {
            Ended::Finished => Ok(()),
            Ended::Stopped => Err(Error::Conflict(conflict(
                "the command was stopped before it finished; it is recorded as killed",
            ))),
            Ended::Refused(detail) => Err(Error::InvalidRequest(invalid(detail))),
            Ended::Lost(detail) => Err(Error::Unknown(unknown(detail))),
        }
    }

    async fn record_start(
        &self,
        session: &SessionId,
        message: &MessageId,
        command: &str,
        event: Option<EventId>,
    ) -> Result<String, Error> {
        let (clock, ids, app) = (self.clock.clone(), self.ids.clone(), self.clone());
        let (owner, message, command) = (session.clone(), message.clone(), command.to_owned());
        tokio::task::spawn_blocking(move || {
            app.on_writer(move |inbox| {
                let authorities = DeterministicAuthorities::new(&*clock, &*ids);
                grapt_session::shell::start(
                    inbox.store_mut(),
                    &authorities,
                    &owner,
                    &message,
                    &command,
                    event.as_ref(),
                )
            })
        })
        .await
        .map_err(|error| Error::Unknown(unknown(error)))?
        .map_err(|error| Error::Unknown(unknown(error)))?
        .map_err(|error| match error {
            ShellRecordError::Repeated => Error::Conflict(conflict(
                "that event identity is already used; no command ran",
            )),
            ShellRecordError::Command => Error::InvalidRequest(invalid(error)),
            error => Error::Unknown(unknown(error)),
        })
    }

    async fn record_end(
        &self,
        session: &SessionId,
        shell: &str,
        result: &ShellResult,
    ) -> Result<(), Error> {
        let (clock, ids, app) = (self.clock.clone(), self.ids.clone(), self.clone());
        let (owner, shell, result) = (session.clone(), shell.to_owned(), result.clone());
        tokio::task::spawn_blocking(move || {
            app.on_writer(move |inbox| {
                let authorities = DeterministicAuthorities::new(&*clock, &*ids);
                grapt_session::shell::end(inbox.store_mut(), &authorities, &owner, &shell, &result)
            })
        })
        .await
        .map_err(|error| Error::Unknown(unknown(error)))?
        .map_err(|error| Error::Unknown(unknown(error)))?
        .map_err(|error| Error::Unknown(unknown(error)))
    }
}

/// The result to record for a run, and how to answer it. A stop records
/// what the command left; a refusal never ran; anything unreadable is lost.
fn settle(
    outcome: Option<Result<ShellResult, UserShellError>>,
    stopped: bool,
) -> (ShellResult, Ended) {
    let lost = |detail: String| {
        let result = ShellResult {
            status: ShellStatus::Lost,
            exit: None,
            output: None,
            detail: Some(detail.clone()),
        };
        (result, Ended::Lost(detail))
    };
    match outcome {
        Some(Ok(result)) if !stopped || result.status == ShellStatus::Exited => {
            (result, Ended::Finished)
        }
        Some(Ok(result)) => (user_shell_stopped(result.output), Ended::Stopped),
        // Whatever a stopped run reports, the stop is what ended it.
        Some(Err(_)) if stopped => (user_shell_stopped(None), Ended::Stopped),
        Some(Err(UserShellError::Refused { detail, .. })) => {
            let result = ShellResult {
                status: ShellStatus::Refused,
                exit: None,
                output: None,
                detail: Some(detail.clone()),
            };
            (result, Ended::Refused(detail))
        }
        Some(Err(error)) => lost(error.to_string()),
        None => lost(format!(
            "the stop did not settle within {} s; the command may still be running",
            STOP_SETTLE.as_secs()
        )),
    }
}

fn busy() -> Error {
    Error::Conflict(conflict(
        "the Session is running a turn or another command; wait for it to finish",
    ))
}

fn lookup(application: &ServerApplication, session: &SessionId) -> Result<(), Error> {
    context::require_session(application, session).map_err(|error| match error {
        SessionLookupApplicationError::Unavailable => Error::InvalidRequest(invalid(
            "History is temporarily unavailable; retry the request",
        )),
        SessionLookupApplicationError::SessionNotFound(value) => Error::SessionNotFound(value),
        SessionLookupApplicationError::InvalidRequest(value) => Error::InvalidRequest(value),
    })
}
