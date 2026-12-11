//! A discovered service owns its lifetime independently of this terminal.

use std::path::Path;
use std::process::Stdio;

use tokio::process::Command;

use super::hosted::TerminalHost;
use crate::command::terminal::TerminalCommand;
use crate::{CommandFailure, DiscoveredService, ExitClass};

/// `grapt tui`: the interface's own arguments, unchanged, for the interface
/// this process serves on a service another process runs. A launcher that
/// already holds a profile and Session opens it this way. The standalone
/// command line serves no interface and names the programs that do.
pub(super) async fn direct(
    arguments: Vec<std::ffi::OsString>,
    host: &dyn TerminalHost,
) -> Result<u8, CommandFailure> {
    match host.attached(arguments) {
        Some(interface) => interface.await.map_err(super::hosted::refusal),
        None => Err(CommandFailure::new(
            ExitClass::Usage,
            "this command line serves no interface; run `grapt tui` from an installed grapt, or the grapt-tui development binary with the same arguments".to_owned(),
        )),
    }
}

/// Open the interface on a running service: in this process when the host
/// serves one, otherwise through the terminal binary beside this one.
pub(super) async fn run(
    command: &TerminalCommand,
    terminal: &Path,
    directory: &str,
    ready: DiscoveredService,
    host: &dyn TerminalHost,
) -> Result<u8, CommandFailure> {
    let health = ready
        .product_health()
        .map_err(|error| error.to_string())?
        .encoded()
        .map_err(|error| error.to_string())?;
    println!(
        "{}",
        crate::operator_text::opening_repository(directory, cfg!(windows))
    );
    let arguments =
        super::selection::attached_arguments(command, directory, &health, &ready).await?;
    if let Some(interface) = host.attached(arguments.clone()) {
        return interface.await.map_err(super::hosted::refusal);
    }
    let mut ui = Command::new(terminal)
        .args(arguments)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            format!(
                "terminal cannot start: {:?}; extract grapt-tui beside grapt",
                error.kind()
            )
        })?;
    tokio::select! {
        status = ui.wait() => {
            let status = status
                .map_err(|error| format!("terminal exit is unreadable: {:?}", error.kind()))?;
            Ok(if status.success() { 0 } else { 1 })
        }
        signal = tokio::signal::ctrl_c() => {
            super::finish_terminal(&mut ui)
                .await
                .map_err(super::ChildCleanupError::into_command_failure)?;
            signal.map_err(|error| format!("cancellation observer failed: {:?}", error.kind()))?;
            Ok(130)
        }
    }
}

#[cfg(all(test, unix))]
mod tests;
