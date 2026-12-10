//! `v2.session.shell`: run a command a person typed in their Session's
//! directory, once, while no turn runs, and record it for the transcript and
//! the next turn.
use grapt_api::wire::{
    SessionLookupApplicationError, SessionShellApplicationError as Error, SessionShellRequestDto,
    WireId,
};
use grapt_api::SealedPrincipal;
use grapt_session::shell::MAX_COMMAND_BYTES;
use grapt_types::{AgentId, DeterministicAuthorities, IdAuthority, MessageId, SessionId};

use super::{
    context,
    execution::UserShellError,
    wire_dto::{conflict, invalid, unknown},
    ServerApplication,
};

impl ServerApplication {
    pub(crate) async fn run_user_shell(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<SessionId>,
        request: SessionShellRequestDto,
    ) -> Result<(), Error> {
        let session = session_id.into_inner();
        let value =
            serde_json::to_value(request).map_err(|error| Error::InvalidRequest(invalid(error)))?;
        let command = value
            .get("command")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if command.trim().is_empty() || command.len() > MAX_COMMAND_BYTES {
            return Err(Error::InvalidRequest(invalid(
                "a shell command must be nonempty text of at most 16 KiB",
            )));
        }
        // The reservation excludes admitted and running turns, and any other
        // command, until this one is recorded. It holds no lock across awaits.
        let app = self.clone();
        let guarded = session.clone();
        let (idle, agent) = tokio::task::spawn_blocking(move || {
            lookup(&app, &guarded)?;
            let idle = app.wake_slots.reserve_idle(&guarded).map_err(|_| busy())?;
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
        let running = self.executor.user_shell(
            session.clone(),
            message.clone(),
            agent,
            principal,
            command.clone(),
        );
        // A stop drains the permits this reservation holds: it ends the
        // command (dropping the effect kills its process group) and records
        // nothing, because what the command printed was never collected.
        let result = tokio::select! {
            result = running => result,
            () = idle.stopped() => {
                return Err(Error::InvalidRequest(invalid(
                    "the command was stopped before it finished; nothing was recorded",
                )));
            }
        }
        .map_err(|error| match error {
            // Permission, plan mode and sandbox refusals name their cause.
            UserShellError::Refused { detail, .. } => Error::InvalidRequest(invalid(detail)),
            error => Error::Unknown(unknown(error)),
        })?;
        let (clock, ids) = (self.clock.clone(), self.ids.clone());
        let owner = session.clone();
        let app = self.clone();
        tokio::task::spawn_blocking(move || {
            app.on_writer(move |inbox| {
                let authorities = DeterministicAuthorities::new(&*clock, &*ids);
                grapt_session::shell::record(
                    inbox.store_mut(),
                    &authorities,
                    &owner,
                    &message,
                    &command,
                    &result,
                )
            })
        })
        .await
        .map_err(|error| Error::Unknown(unknown(error)))?
        .map_err(|error| Error::Unknown(unknown(error)))?
        .map_err(|error| Error::Unknown(unknown(error)))?;
        drop(idle);
        self.hub
            .invalidate_session_because(&session, "shell command recorded; reload durable history");
        Ok(())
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
