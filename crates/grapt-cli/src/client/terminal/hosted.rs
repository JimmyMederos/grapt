//! A terminal whose service and interface the embedding host runs in this
//! process. The service ends with the interface, as an owned child does.

use crate::command::terminal::TerminalCommand;
use crate::host::{HostFailure, HostFuture, HostedTerminal};
use crate::CommandFailure;

pub(super) async fn run(
    command: &TerminalCommand,
    directory: &str,
    hosted: HostFuture<'_, Result<Box<dyn HostedTerminal>, HostFailure>>,
) -> Result<u8, CommandFailure> {
    crate::client::chatgpt::renew_before_start(&command.profile).await?;
    let hosted = hosted.await.map_err(refusal)?;
    println!(
        "{}",
        crate::operator_text::opening_repository(directory, cfg!(windows))
    );
    // A failed selection drops `hosted` before its interface runs; the host
    // stops the service then.
    let chosen =
        super::selection::choose(command, directory, || hosted.client().map_err(refusal)).await?;
    let arguments = super::interface_arguments(
        &command.profile,
        directory,
        None,
        command.preset,
        chosen.effort,
        chosen.session.as_ref(),
    );
    hosted.run(arguments).await.map_err(refusal)
}

fn refusal(failure: HostFailure) -> CommandFailure {
    CommandFailure::new(failure.class, failure.message)
}
