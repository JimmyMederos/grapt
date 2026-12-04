//! Explicit CLI selection creates one Session before launching the terminal.

use crate::command::terminal::TerminalCommand;
use crate::{ApiClient, CliLimits, CommandFailure, DiscoveredService};
use grapt_api::u3a::DtoString;
use grapt_types::SessionId;
use std::path::Path;
use tokio::process::Command;

pub(super) async fn launch(
    command: &TerminalCommand,
    terminal: &Path,
    directory: &str,
    health: &str,
    ready: &DiscoveredService,
) -> Result<Command, CommandFailure> {
    let chosen = choose(command, directory, || {
        ApiClient::from_discovered(ready, CliLimits::production()).map_err(Into::into)
    })
    .await?;
    Ok(super::terminal_command(
        terminal,
        &command.profile,
        directory,
        health,
        command.preset,
        chosen.effort,
        chosen.session.as_ref(),
    ))
}

/// What the interface opens: the selected Session, and the effort it still
/// applies itself when no Session was created.
pub(super) struct Chosen<'a> {
    pub(super) session: Option<SessionId>,
    pub(super) effort: Option<&'a str>,
}

/// Create the selected Session through the service `client` reaches, if the
/// user selected one. With no selection, no client is made.
pub(super) async fn choose<'a>(
    command: &'a TerminalCommand,
    directory: &str,
    client: impl FnOnce() -> Result<ApiClient, CommandFailure>,
) -> Result<Chosen<'a>, CommandFailure> {
    if command.selection.is_empty() {
        return Ok(Chosen {
            session: None,
            effort: command.reasoning_effort.as_deref(),
        });
    }
    let client = client()?;
    let directory = DtoString::try_new(directory.to_owned())
        .map_err(|_| "repository directory exceeds its wire bound")?;
    let created = client
        .create_session_at_selected(directory, &command.selection)
        .await
        .map_err(|error| CommandFailure::from(error).context("cannot start selected session"))?;
    let session = created.data().get().id().get().as_inner().clone();
    if let Some(effort) = command.reasoning_effort.as_deref() {
        client
            .select_reasoning_effort(&session, effort)
            .await
            .map_err(|error| {
                CommandFailure::from(error).context("cannot select reasoning effort")
            })?;
    }
    Ok(Chosen {
        session: Some(session),
        effort: None,
    })
}
