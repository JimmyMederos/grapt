//! The services this process hosts for the command line: the terminal's, a
//! command's own and a volatile run's, each an embedded host in place of a
//! product child.
//!
//! A host still publishes its endpoint and credential, so a second process
//! attaches to it as to a product child. A command's host lives until the
//! command ends; the terminal's ends with its interface. A connection
//! command's service is still a product child. An interface opened on a
//! service another process runs is served here too, never by a sibling
//! terminal binary.
use std::ffi::OsString;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use grapt_cli::{
    ApiClient, CliHost, CommandFailure, ExitClass, Finished, HostFailure, HostFuture,
    HostedTerminal, ServiceStart, StartPurpose, TerminalStart,
};
use grapt_product::embed::{self, EmbedMode};

use crate::client::client;
use crate::hosts::{DrainError, Hosts};
use crate::interface::Interface;
use crate::process_log::{Destination, ProcessLog};

/// How long a host may take to become ready, as for a product child.
const READY_ALLOWANCE: Duration = Duration::from_secs(30);

#[derive(Debug, Default)]
pub(crate) struct AppHost {
    hosts: Arc<Hosts>,
    log: ProcessLog,
}

impl AppHost {
    /// Stop whatever is still running once the command line has returned.
    /// Its `finish` normally left nothing. Call it off the runtime.
    pub(crate) fn drain(&self) -> Result<usize, DrainError> {
        self.hosts.drain()
    }
}

impl CliHost for AppHost {
    fn doctor(
        &self,
        profile: Option<std::path::PathBuf>,
    ) -> Option<HostFuture<'_, Result<grapt_cli::doctor::DoctorChecks, HostFailure>>> {
        Some(Box::pin(async move {
            tokio::task::spawn_blocking(move || crate::doctor::collect(profile))
                .await
                .map_err(|_| HostFailure {
                    class: ExitClass::Child,
                    message: "diagnostic worker failed".to_owned(),
                })
        }))
    }

    fn placeholder(&self, path: &Path) -> bool {
        grapt_sandbox::vacant(path)
    }

    /// This executable dispatches every server verb, so a declined start runs it.
    fn product_binary(&self) -> Option<std::path::PathBuf> {
        std::env::current_exe().ok()
    }

    fn terminal<'a>(
        &'a self,
        start: &'a TerminalStart,
    ) -> Option<HostFuture<'a, Result<Box<dyn HostedTerminal>, HostFailure>>> {
        if grapt_service::launcher_environment::require_unbound().is_err() {
            return None;
        }
        Some(Box::pin(async move {
            self.log.install(Destination::Profile(&start.profile))?;
            let root = start.profile.clone();
            let approval = start.approval.clone();
            let ticket = self
                .hosts
                .start(move || {
                    let root = match approval {
                        Some(approval) => embed::approve(&root, &approval)?,
                        None => root,
                    };
                    embed::start(EmbedMode::Profile { root }, READY_ALLOWANCE)
                })
                .await?;
            let interface = Interface::new(ticket, Arc::clone(&self.hosts));
            Ok(Box::new(interface) as Box<dyn HostedTerminal>)
        }))
    }

    fn attached_info(&self, arguments: &[String]) -> Option<Result<u8, HostFailure>> {
        let [flag] = arguments else {
            return None;
        };
        if !matches!(flag.as_str(), "--help" | "-h" | "--version" | "-V") {
            return None;
        }
        // A caller already running on Tokio uses the normal async join.
        if tokio::runtime::Handle::try_current().is_ok() {
            return None;
        }
        // Keep the same terminal ownership and panic boundary as a live
        // attachment. The interface itself owns the text and exit status.
        let flag = OsString::from(flag);
        let name = "attached interface";
        let worker = crate::hosts::spawn(name, move || {
            let _terminal = crate::process_log::TerminalOwned::claim();
            grapt_tui::run_with_arguments([flag])
        });
        Some(worker.and_then(|(thread, mut answer)| {
            thread.join().map_err(|_| crate::hosts::panicked(name))?;
            let status = answer
                .try_recv()
                .map_err(|_| crate::hosts::panicked(name))?;
            Ok(u8::from(status != ExitCode::SUCCESS))
        }))
    }

    /// The interface over a service another process runs, on a thread of its
    /// own: it owns the terminal and shares the command line's runtime.
    fn attached(
        &self,
        arguments: Vec<OsString>,
    ) -> Option<HostFuture<'_, Result<u8, HostFailure>>> {
        Some(Box::pin(async move {
            let runtime = crate::client::runtime()?;
            self.hosts
                .on_own_thread("attached interface", move || {
                    let terminal = crate::process_log::TerminalOwned::claim();
                    let status = grapt_tui::run_on(arguments, None, runtime);
                    drop(terminal);
                    if status == ExitCode::SUCCESS {
                        0
                    } else {
                        1
                    }
                })
                .await
        }))
    }

    fn can_skip_finish(&self) -> bool {
        self.hosts.is_idle()
    }

    fn finish(&self) -> Option<HostFuture<'_, Finished>> {
        Some(Box::pin(async move {
            let hosts = Arc::clone(&self.hosts);
            // Unregistered: the drain joins every registered thread.
            let failure = match crate::hosts::spawn("embedded host stop", move || hosts.drain()) {
                Ok((_thread, answer)) => match answer.await {
                    Ok(drained) => drained
                        .err()
                        .map(|error| CommandFailure::caused_by(ExitClass::Child, error)),
                    Err(_) => {
                        self.hosts.detach();
                        let failure = crate::hosts::panicked("embedded host stop");
                        Some((failure.class, failure.message).into())
                    }
                },
                // Nothing stopped the hosts; they may still run at exit.
                Err(failure) => {
                    self.hosts.detach();
                    Some((failure.class, failure.message).into())
                }
            };
            Finished::new(failure, self.hosts.detached())
        }))
    }

    fn start_service<'a>(
        &'a self,
        start: &'a ServiceStart,
    ) -> Option<HostFuture<'a, Result<ApiClient, HostFailure>>> {
        if grapt_service::launcher_environment::require_unbound().is_err() {
            return None;
        }
        if start
            .product
            .as_deref()
            .is_some_and(|product| !this_executable(product))
        {
            return None;
        }
        let (mode, destination) = match start.purpose {
            StartPurpose::Command => (
                EmbedMode::Profile {
                    root: start.root.clone(),
                },
                Destination::Profile(&start.root),
            ),
            StartPurpose::Ephemeral => (
                EmbedMode::Ephemeral {
                    provider_profile: start.root.clone(),
                },
                Destination::Stderr,
            ),
            // A connection command's product child serves connections
            // alone, creating no Session store; a full host here would.
            _ => return None,
        };
        Some(Box::pin(async move {
            self.log.install(destination)?;
            let ticket = self
                .hosts
                .start(move || embed::start(mode, READY_ALLOWANCE))
                .await?;
            client(&ticket.service, ticket.credential)
        }))
    }
}

/// Whether `product` is this executable: the only product this process can
/// host. Any other is the user's choice of binary, started as a child.
fn this_executable(product: &Path) -> bool {
    let canonical = |path: &Path| std::fs::canonicalize(path).ok();
    std::env::current_exe()
        .ok()
        .and_then(|current| canonical(&current))
        .is_some_and(|current| canonical(product).as_ref() == Some(&current))
}
