//! A terminal whose service and interface the embedding host runs in this
//! process. The service ends with the interface, as an owned child does.

use std::future::Future;

use crate::command::terminal::TerminalCommand;
use crate::host::{HostFailure, HostFuture, HostedTerminal};
use crate::{CommandFailure, ExitClass};

pub(super) async fn run(
    command: &TerminalCommand,
    directory: &str,
    hosted: HostFuture<'_, Result<Box<dyn HostedTerminal>, HostFailure>>,
) -> Result<u8, CommandFailure> {
    crate::client::chatgpt::renew_before_start(&command.profile).await?;
    // An abandoned start finishes on the host's side, which then stops it.
    let hosted = cancellable(hosted).await?.map_err(refusal)?;
    println!(
        "{}",
        crate::operator_text::opening_repository(directory, cfg!(windows))
    );
    // A failed or cancelled selection drops `hosted` before its interface
    // runs; the host stops the service then.
    let chosen = cancellable(super::selection::choose(command, directory, || {
        hosted.client().map_err(refusal)
    }))
    .await??;
    let arguments = super::selection::interface_arguments(
        &command.profile,
        directory,
        None,
        command.preset,
        chosen.effort,
        chosen.session.as_ref(),
    );
    hosted.run(arguments).await.map_err(refusal)
}

/// `work`'s result, unless the user cancels before it is ready. Once the
/// interface runs, it owns the terminal and its own cancellation.
async fn cancellable<T>(work: impl Future<Output = T>) -> Result<T, CommandFailure> {
    tokio::select! {
        result = work => Ok(result),
        signal = tokio::signal::ctrl_c() => Err(match signal {
            Ok(()) => CommandFailure::new(ExitClass::Cancelled, "terminal startup cancelled".to_owned()),
            Err(error) => format!("startup cancellation observer failed: {:?}", error.kind()).into(),
        }),
    }
}

fn refusal(failure: HostFailure) -> CommandFailure {
    CommandFailure::new(failure.class, failure.message)
}
