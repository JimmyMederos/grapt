//! Explicit CLI selection creates one Session before launching the terminal.

use crate::command::terminal::TerminalCommand;
use crate::{ApiClient, CliLimits, CommandFailure, DiscoveredService};
use grapt_api::wire::DtoString;
use grapt_types::SessionId;
use std::path::Path;

/// The interface's arguments for a discovered service, after creating the
/// Session the user selected through it.
pub(super) async fn attached_arguments(
    command: &TerminalCommand,
    directory: &str,
    health: &str,
    ready: &DiscoveredService,
) -> Result<Vec<std::ffi::OsString>, CommandFailure> {
    let chosen = choose(command, directory, || {
        ApiClient::from_discovered(ready, CliLimits::production()).map_err(Into::into)
    })
    .await?;
    Ok(interface_arguments(
        &command.profile,
        directory,
        Some(health),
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

/// The Session the user named, or create the selected one through the
/// service `client` reaches. With neither, no client is made.
pub(super) async fn choose<'a>(
    command: &'a TerminalCommand,
    directory: &str,
    client: impl FnOnce() -> Result<ApiClient, CommandFailure>,
) -> Result<Chosen<'a>, CommandFailure> {
    if let Some(session) = &command.session {
        return Ok(Chosen {
            session: Some(session.clone()),
            effort: None,
        });
    }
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
        .create_session_at_selected(
            directory,
            command.selection.agent.as_ref(),
            command.selection.model_ref(),
            grapt_types::SessionLaunch::Interactive,
        )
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

/// The interface's options. A service this process hosts needs no health
/// pin: the interface reaches it in process, never through a published
/// endpoint another product could hold.
pub(super) fn interface_arguments(
    profile: &Path,
    directory: &str,
    health: Option<&str>,
    preset: Option<&str>,
    effort: Option<&str>,
    session: Option<&grapt_types::SessionId>,
) -> Vec<std::ffi::OsString> {
    let mut arguments = vec!["--service".into(), profile.as_os_str().to_owned()];
    match session {
        Some(session) => arguments.extend(["--session".into(), session.as_str().into()]),
        None => arguments.extend(["--directory".into(), directory.into()]),
    }
    if let Some(health) = health {
        arguments.extend(["--expect-health".into(), health.into()]);
    }
    arguments.extend(preset.into_iter().map(|name| {
        if name == "bypass" {
            "--dangerously-bypass-permissions".into()
        } else {
            format!("--{name}").into()
        }
    }));
    if let Some(effort) = effort {
        arguments.extend(["--reasoning-effort".into(), effort.into()]);
    }
    arguments
}
