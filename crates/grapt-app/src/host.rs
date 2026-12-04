//! The services this process hosts for the command line: the terminal's, a
//! command's own and a volatile run's, each an embedded host in place of a
//! product child.
//!
//! A host still publishes its endpoint and credential, so a second process
//! attaches to it as to a product child. A command's host lives until the
//! command ends; the terminal's ends with its interface.
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use grapt_api::LocalHost;
use grapt_cli::{
    ApiClient, CliHost, CliLimits, ExitClass, HostFailure, HostFuture, HostedTerminal,
    ServiceStart, StartPurpose, TerminalStart,
};
use grapt_client_transport::http::BasicCredential;
use grapt_product::embed::{self, EmbedError, EmbedMode, EmbeddedHost};

use crate::interface::Interface;
use crate::process_log::{Destination, ProcessLog};

/// How long a host may take to become ready, as for a product child.
const READY_ALLOWANCE: Duration = Duration::from_secs(30);

/// How long a host may take to drain and release its profile.
pub(crate) const STOP_ALLOWANCE: Duration = embed::DROP_STOP_ALLOWANCE;

#[derive(Debug, Default)]
pub(crate) struct AppHost {
    started: Arc<Started>,
    log: ProcessLog,
}

impl AppHost {
    /// Stop every host still running for a command. Call it off the runtime,
    /// once the command has ended.
    pub(crate) fn stop_started(&self) -> Result<(), String> {
        self.started.stop_all()
    }
}

impl CliHost for AppHost {
    fn terminal<'a>(
        &'a self,
        start: &'a TerminalStart,
    ) -> Option<HostFuture<'a, Result<Box<dyn HostedTerminal>, HostFailure>>> {
        Some(Box::pin(async move {
            unbound()?;
            self.log.install(Destination::Profile(&start.profile))?;
            let root = start.profile.clone();
            let approval = start.approval.clone();
            let host = crate::own_thread::run("embedded host start", move || {
                let root = match approval {
                    Some(approval) => embed::approve(&root, &approval)?,
                    None => root,
                };
                embed::start(EmbedMode::Profile { root }, READY_ALLOWANCE)
            })
            .await?
            .map_err(refused)?;
            let interface = Interface::new(host, Arc::clone(&self.started))?;
            Ok(Box::new(interface) as Box<dyn HostedTerminal>)
        }))
    }

    fn start_service<'a>(
        &'a self,
        start: &'a ServiceStart,
    ) -> Option<HostFuture<'a, Result<ApiClient, HostFailure>>> {
        if start
            .product
            .as_deref()
            .is_some_and(|product| !this_executable(product))
        {
            return None;
        }
        let (mode, destination) = match start.purpose {
            StartPurpose::Command | StartPurpose::Connections { exists: true } => (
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
            // The product creates a missing profile before its log can be
            // opened there, so a product child starts this one.
            _ => return None,
        };
        Some(Box::pin(async move {
            unbound()?;
            self.log.install(destination)?;
            let host = crate::own_thread::run("embedded host start", move || {
                embed::start(mode, READY_ALLOWANCE)
            })
            .await?
            .map_err(refused)?;
            let client = credential(&host).and_then(|credential| client(&host, credential));
            self.started.keep(host);
            client
        }))
    }
}

/// Hosts started for commands, stopped once the command line returns.
#[derive(Debug, Default)]
pub(crate) struct Started(Mutex<Vec<EmbeddedHost>>);

impl Started {
    /// Hold `host` until the command line returns. Its caller may be a
    /// runtime worker, so should a panic have poisoned the list, `host` stops
    /// on a thread of its own instead, as it is dropped there.
    pub(crate) fn keep(&self, host: EmbeddedHost) {
        match self.0.lock() {
            Ok(mut hosts) => hosts.push(host),
            Err(_) => {
                // A thread that cannot start drops `host` here: the stop then
                // blocks this caller, but still happens.
                let _stopping = std::thread::Builder::new()
                    .name("embedded host stop".to_owned())
                    .spawn(move || drop(host));
            }
        }
    }

    fn stop_all(&self) -> Result<(), String> {
        let hosts = self.0.lock().map(|mut hosts| std::mem::take(&mut *hosts)).map_err(|_| {
            "a panic left the embedded hosts unstoppable; each releases its profile when this process exits, so check its server log before restarting".to_owned()
        })?;
        let failures: Vec<String> = hosts
            .into_iter()
            .filter_map(|host| host.shutdown(STOP_ALLOWANCE).err())
            .map(|error| error.to_string())
            .collect();
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    }
}

/// The credential a client of `host` presents.
pub(crate) fn credential(host: &EmbeddedHost) -> Result<BasicCredential, HostFailure> {
    let credential = host.credential();
    BasicCredential::new(credential.username(), credential.secret()).map_err(|error| HostFailure {
        class: ExitClass::Authentication,
        message: format!("embedded host credential is unusable: {error}; restart to mint another"),
    })
}

/// A client of `host` served in process on the caller's runtime.
pub(crate) fn client(
    host: &EmbeddedHost,
    credential: BasicCredential,
) -> Result<ApiClient, HostFailure> {
    let runtime = tokio::runtime::Handle::try_current().map_err(|_| HostFailure {
        class: ExitClass::Child,
        message: "an in-process client needs the command line's runtime".to_owned(),
    })?;
    let local = LocalHost::on(host.service().clone(), runtime);
    ApiClient::in_process(local, credential, CliLimits::production()).map_err(|error| HostFailure {
        class: error.exit_class(),
        message: error.to_string(),
    })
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

/// A host in this process shares its environment, which it cannot scrub as
/// it would a child's, so it refuses a launcher's inherited identity.
fn unbound() -> Result<(), HostFailure> {
    grapt_service::launcher_environment::require_unbound().map_err(|_| HostFailure {
        class: ExitClass::Refused,
        message: "embedded service refused: this process inherited a StateEngine identity or session capability; remove the launcher identity variables, or start a separate service with `grapt service start` and attach to it".to_owned(),
    })
}

fn refused(error: EmbedError) -> HostFailure {
    let class = match error {
        EmbedError::Contended(_) => ExitClass::Discovery,
        _ => ExitClass::Child,
    };
    HostFailure {
        class,
        message: error.to_string(),
    }
}
