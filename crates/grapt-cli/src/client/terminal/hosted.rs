//! A terminal whose service and interface the embedding host runs in this
//! process. The service ends with the interface, as an owned child does.

use std::ffi::OsString;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

use crate::command::terminal::TerminalCommand;
use crate::{ApiClient, CommandFailure, ExitClass, HostFailure};

/// An answer the CLI awaits.
type Pending<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The terminal's own service, which the standalone CLI would start as a
/// child for the interface it launches.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TerminalStart {
    /// The profile the service serves and the interface reads.
    pub profile: PathBuf,
    /// The encoded profile trust decision the service installs first, when
    /// the user just made one.
    pub approval: Option<String>,
}

/// A started terminal service, waiting for its interface.
pub trait HostedTerminal: Send {
    /// A client of the service, for what the CLI does before the interface
    /// opens, such as creating the Session the user selected.
    fn client(&self) -> Result<ApiClient, HostFailure>;

    /// Run the interface with `arguments`, the options the standalone CLI
    /// passes to its terminal process, then stop the service. The interface's
    /// exit status.
    fn run(self: Box<Self>, arguments: Vec<OsString>) -> Pending<'static, Result<u8, HostFailure>>;
}

/// Whoever may serve the terminal in place of the product child.
pub trait TerminalHost: Sync {
    /// The terminal's service for `start`, started once awaited, or `None`
    /// for the product child.
    fn terminal<'a>(
        &'a self,
        start: &'a TerminalStart,
    ) -> Option<Pending<'a, Result<Box<dyn HostedTerminal>, HostFailure>>>;

    /// The binary that serves the product verbs in place of `grapt-server`
    /// beside this executable, when the host is one.
    fn product_binary(&self) -> Option<PathBuf> {
        None
    }

    /// Run the interface in this process with `arguments` over a service that
    /// is already running, to its exit status, or `None` to start the
    /// terminal process instead.
    fn attached(&self, _arguments: Vec<OsString>) -> Option<Pending<'_, Result<u8, HostFailure>>> {
        None
    }
}

pub(super) async fn run(
    command: &TerminalCommand,
    directory: &str,
    hosted: Pending<'_, Result<Box<dyn HostedTerminal>, HostFailure>>,
) -> Result<u8, CommandFailure> {
    crate::client::chatgpt::renew_before_start(&command.profile)
        .await
        .map_err(|error| CommandFailure::caused_by(crate::ExitClass::Usage, error))?;
    // An abandoned start finishes on the host's side, which then stops it.
    let mut hosted = cancellable(hosted).await?.map_err(refusal)?;
    println!(
        "{}",
        crate::operator_text::opening_repository(directory, cfg!(windows))
    );
    // A failed or cancelled selection drops `hosted` before its interface
    // runs; the host stops the service then.
    // The terminal is Send, but it need not be Sync. Lend it exclusively
    // to the deferred selection until the interface takes ownership.
    let service = hosted.as_mut();
    let chosen = cancellable(super::selection::choose(command, directory, move || {
        service.client().map_err(refusal)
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

pub(super) fn refusal(failure: HostFailure) -> CommandFailure {
    CommandFailure::new(failure.class, failure.message)
}
