//! What a process embedding this CLI supplies in place of the processes the
//! standalone CLI starts: its interactive terminal, its server, and the
//! service a command would otherwise start as a child.
//!
//! Every hook is optional. A hook that answers `None` leaves the standalone
//! behaviour in place, so a host intercepts only what it can serve itself.
//! Explicit remote services are never offered to a host, and a discovered
//! one only as the interface's arguments, for a host that runs the interface
//! in its own process. A profile's start, the terminal's included, is offered only once its trust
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
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use crate::client::terminal::{HostedTerminal, TerminalHost, TerminalStart};
use crate::execution::Execution;
use crate::{ApiClient, CommandFailure, ExitClass, HostFailure};

/// A host's answer, awaited by the CLI.
pub type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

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

/// The hooks a process embedding this CLI may answer.
pub trait CliHost: Send + Sync {
    /// Local readiness checks owned by the assembled product.
    fn doctor(
        &self,
        _profile: Option<PathBuf>,
    ) -> Option<HostFuture<'_, Result<crate::doctor::DoctorChecks, HostFailure>>> {
        None
    }

    /// The interactive terminal's service for `start`. Start nothing until
    /// the answer is awaited: the CLI renews the profile's sign-in between.
    fn terminal<'a>(
        &'a self,
        _start: &'a TerminalStart,
    ) -> Option<HostFuture<'a, Result<Box<dyn HostedTerminal>, HostFailure>>> {
        None
    }

    /// Answer a direct interface invocation that needs no service or
    /// runtime. Return None for a regular attachment.
    fn attached_info(&self, _arguments: &[String]) -> Option<Result<u8, HostFailure>> {
        None
    }

    /// Run the interface with `arguments` over the running service the
    /// profile publishes, in this process, to its exit status. Answer `None`
    /// to leave the standalone CLI starting the terminal binary.
    fn attached(
        &self,
        _arguments: Vec<OsString>,
    ) -> Option<HostFuture<'_, Result<u8, HostFailure>>> {
        None
    }

    /// Whether `path` only holds a missing protected name for a sandboxed
    /// command that is running now, so it is no profile of the user's.
    fn placeholder(&self, _path: &Path) -> bool {
        false
    }

    /// `serve` with `arguments`, the words after it. Its exit status.
    fn serve<'a>(&'a self, _arguments: &'a [String]) -> Option<HostFuture<'a, u8>> {
        None
    }

    /// Return true only when this invocation needs no finish hook at all.
    /// By default even constructing the finish future runs inside Tokio.
    fn can_skip_finish(&self) -> bool {
        false
    }

    /// Stop every service the host started for this invocation, once its
    /// command has ended. The CLI awaits it while it still holds the
    /// installation's shared guard, so no update replaces the installation
    /// under a service still draining.
    fn finish(&self) -> Option<HostFuture<'_, Finished>> {
        None
    }

    /// A client for `start`, served without a child process.
    fn start_service<'a>(
        &'a self,
        _start: &'a ServiceStart,
    ) -> Option<HostFuture<'a, Result<ApiClient, HostFailure>>> {
        None
    }

    /// The binary a declined start runs as its product child, when the host's
    /// own executable serves the product verbs and no `grapt-server` is needed.
    fn product_binary(&self) -> Option<PathBuf> {
        None
    }
}

/// How a host's services ended.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Finished {
    /// Why a service did not stop cleanly, if one did not.
    pub failure: Option<CommandFailure>,
    /// Whether a service may still be running on a thread nothing waits
    /// for. The CLI then holds the installation's shared guard until the
    /// process exits, which ends that thread with it.
    pub detached: bool,
}

impl Finished {
    pub fn new(failure: Option<CommandFailure>, detached: bool) -> Self {
        Self { failure, detached }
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

    /// `code`, or a failure status when the host's services did not stop
    /// cleanly, reported here; and whether one may still be running.
    pub(crate) fn finish(&self, code: i32) -> Execution<'_, (i32, bool)> {
        let Some(host) = self.0.as_ref().filter(|host| !host.can_skip_finish()) else {
            return Execution::Ready((code, false));
        };
        Execution::deferred(async move {
            let Some(finished) = host.finish() else {
                return (code, false);
            };
            let Finished { failure, detached } = finished.await;
            let code = match failure {
                None => code,
                Some(failure) => {
                    crate::bounded_stderr::write_line_within(
                        format!("grapt: {failure}"),
                        crate::bounded_stderr::EXIT_NOTICE_BOUND,
                    )
                    .await;
                    if code == 0 {
                        i32::from(failure.exit_class().code())
                    } else {
                        code
                    }
                }
            };
            (code, detached)
        })
    }

    pub(crate) fn attached_info(&self, arguments: &[String]) -> Option<Result<u8, HostFailure>> {
        self.0.as_ref()?.attached_info(arguments)
    }

    pub(crate) async fn serve(&self, arguments: &[String]) -> Option<u8> {
        Some(self.0.as_ref()?.serve(arguments)?.await)
    }

    pub(crate) fn doctor(
        &self,
        profile: Option<PathBuf>,
    ) -> Option<HostFuture<'_, Result<crate::doctor::DoctorChecks, HostFailure>>> {
        self.0.as_ref()?.doctor(profile)
    }

    /// Whether the host knows `path` as a running sandboxed command's hold.
    pub(crate) fn placeholder(&self, path: &Path) -> bool {
        self.0.as_ref().is_some_and(|host| host.placeholder(path))
    }

    /// The host's own product binary, when it names one.
    pub(crate) fn product_binary(&self) -> Option<PathBuf> {
        self.0.as_ref()?.product_binary()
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

impl TerminalHost for Host {
    fn terminal<'a>(
        &'a self,
        start: &'a TerminalStart,
    ) -> Option<HostFuture<'a, Result<Box<dyn HostedTerminal>, HostFailure>>> {
        self.0.as_ref()?.terminal(start)
    }

    fn attached(
        &self,
        arguments: Vec<OsString>,
    ) -> Option<HostFuture<'_, Result<u8, HostFailure>>> {
        self.0.as_ref()?.attached(arguments)
    }

    fn product_binary(&self) -> Option<PathBuf> {
        Host::product_binary(self)
    }
}
