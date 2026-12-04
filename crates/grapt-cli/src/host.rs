//! What a process embedding this CLI supplies in place of the processes the
//! standalone CLI starts: its interactive terminal, its server, and the
//! service a command would otherwise start as a child.
//!
//! Every hook is optional. A hook that answers `None` leaves the standalone
//! behaviour in place, so a host intercepts only what it can serve itself.
//! Explicit remote and discovered services are never offered to a host. A
//! profile's start, the terminal's included, is offered only once its trust
//! and setup are settled and no running service was found; an
//! explicit `--embedded` or `--ephemeral` start never looks for one, as the
//! standalone CLI never does. A background run starts nothing, and `launch`
//! and `service` keep starting detached product processes.
//!
//! A start that names a product binary is the user's choice of binary: a
//! host serves it only when that binary is the one the host would run, and
//! declines any other so the standalone CLI starts it.
use std::ffi::OsString;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use crate::{ApiClient, ExitClass};

/// A host's answer, awaited by the CLI.
pub type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Why a host could not provide the service it took on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostFailure {
    pub class: ExitClass,
    pub message: String,
}

/// A service the standalone CLI would start as a child process.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ServiceStart {
    /// The profile the service serves.
    pub root: PathBuf,
    /// The product binary the command named, if it named one.
    pub product: Option<PathBuf>,
    pub purpose: StartPurpose,
}

/// What the started service is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StartPurpose {
    /// A run, attach, ACP or Session command's own service, ending with it.
    Command,
    /// A connection or plugin command's service, on a profile that exists or
    /// that this start creates.
    Connections { exists: bool },
    /// A volatile run on an existing profile; it writes nothing durable.
    Ephemeral,
}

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
    fn run(
        self: Box<Self>,
        arguments: Vec<OsString>,
    ) -> HostFuture<'static, Result<u8, HostFailure>>;
}

/// The hooks a process embedding this CLI may answer.
pub trait CliHost: Send + Sync {
    /// The interactive terminal's service for `start`. Start nothing until
    /// the answer is awaited: the CLI renews the profile's sign-in between.
    fn terminal<'a>(
        &'a self,
        _start: &'a TerminalStart,
    ) -> Option<HostFuture<'a, Result<Box<dyn HostedTerminal>, HostFailure>>> {
        None
    }

    /// `serve` with `arguments`, the words after it. Its exit status.
    fn serve<'a>(&'a self, _arguments: &'a [String]) -> Option<HostFuture<'a, u8>> {
        None
    }

    /// A client for `start`, served without a child process.
    fn start_service<'a>(
        &'a self,
        _start: &'a ServiceStart,
    ) -> Option<HostFuture<'a, Result<ApiClient, HostFailure>>> {
        None
    }
}

/// The host commands run under.
#[derive(Clone, Default)]
pub struct Host(Option<Arc<dyn CliHost>>);

impl std::fmt::Debug for Host {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = if self.0.is_some() {
            "embedded"
        } else {
            "standalone"
        };
        formatter.debug_tuple("Host").field(&kind).finish()
    }
}

impl Host {
    /// Child processes, as the standalone CLI has always started them.
    pub fn standalone() -> Self {
        Self(None)
    }

    /// `host`'s hooks first, the standalone behaviour where it declines.
    pub fn embedded(host: Arc<dyn CliHost>) -> Self {
        Self(Some(host))
    }

    /// The host's terminal service for `start`, started once awaited.
    pub(crate) fn terminal<'a>(
        &'a self,
        start: &'a TerminalStart,
    ) -> Option<HostFuture<'a, Result<Box<dyn HostedTerminal>, HostFailure>>> {
        self.0.as_ref()?.terminal(start)
    }

    pub(crate) async fn serve(&self, arguments: &[String]) -> Option<u8> {
        Some(self.0.as_ref()?.serve(arguments)?.await)
    }

    /// The host's client for `start`, when it takes the start on.
    pub(crate) async fn start_service(
        &self,
        root: PathBuf,
        product: Option<PathBuf>,
        purpose: StartPurpose,
    ) -> Option<Result<ApiClient, (ExitClass, String)>> {
        let host = self.0.as_ref()?;
        let start = ServiceStart {
            root,
            product,
            purpose,
        };
        let started = host.start_service(&start)?.await;
        Some(started.map_err(|failure| (failure.class, failure.message)))
    }
}
