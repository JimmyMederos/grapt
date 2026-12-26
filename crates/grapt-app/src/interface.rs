//! The terminal interface over the terminal's embedded host, and that host's
//! stop once the interface ends or its service fails under it.
//!
//! The interface owns its own thread and the terminal for its whole run. Its
//! in-process connections are served on the command line's multi-thread runtime,
//! since the service's routes may hand off their worker while they commit.
//! A watcher owns the host meanwhile: should the host's prompt driver end
//! unasked, it stops the host at once, so the interface reports the loss
//! rather than waiting on a service that runs nothing.
use std::ffi::OsString;
use std::process::ExitCode;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

use grapt_api::{AuthenticatedApiService, LocalHost};
use grapt_cli::{ApiClient, ExitClass, HostFailure, HostFuture, HostedTerminal};
use grapt_client::http::BasicCredential;
use grapt_product::embed::{EmbedError, EmbeddedHost};
use grapt_tui::service::LocalService;

use crate::hosts::{HostId, Hosts, Ticket, STOP_ALLOWANCE};
use crate::watcher::Watcher;

/// How often the watcher asks whether the host's prompt driver ended.
const WATCH_INTERVAL: Duration = Duration::from_millis(250);

/// A started terminal host waiting for its interface. The host stays in the
/// registry until the interface's own thread takes it, so dropping this
/// anywhere leaves it to the drain.
pub(crate) struct Interface {
    ticket: Ticket,
    hosts: Arc<Hosts>,
}

impl Interface {
    pub(crate) fn new(ticket: Ticket, hosts: Arc<Hosts>) -> Self {
        Self { ticket, hosts }
    }
}

impl HostedTerminal for Interface {
    fn client(&self) -> Result<ApiClient, HostFailure> {
        crate::client::client(&self.ticket.service, self.ticket.credential.clone())
    }

    fn run(
        self: Box<Self>,
        arguments: Vec<OsString>,
    ) -> HostFuture<'static, Result<u8, HostFailure>> {
        let Self { ticket, hosts } = *self;
        Box::pin(async move {
            let Ticket {
                id,
                service,
                credential,
            } = ticket;
            let runtime = crate::client::runtime()?;
            let registry = Arc::clone(&hosts);
            hosts
                .on_own_thread("terminal interface", move || {
                    interface(registry, id, service, credential, arguments, runtime)
                })
                .await?
        })
    }
}

/// Run the interface over the kept host `id`, then stop the host. The
/// interface's status, or every reason the service failed under it.
fn interface(
    hosts: Arc<Hosts>,
    id: HostId,
    service: AuthenticatedApiService,
    credential: BasicCredential,
    arguments: Vec<OsString>,
    runtime: tokio::runtime::Handle,
) -> Result<u8, HostFailure> {
    // The watcher takes the host from the registry only once it runs:
    // should it not start, the host stays kept for the drain. Once started,
    // it is joined however this returns, a panic in the interface included,
    // so the host has stopped by then.
    let local = LocalHost::scoped(service, runtime.clone());
    let routes = local.clone();
    let watcher = Watcher::spawn("embedded host watch", move |done| {
        let host = hosts
            .take(id)
            .ok_or_else(|| ended("its host is no longer kept"))?;
        Ok(watch(host, done, &hosts, &routes))
    })
    .map_err(|error| {
        ended(&format!(
            "its watcher could not start: {:?}; free system resources and retry",
            error.kind()
        ))
    })?;
    let status = {
        let service = Arc::new(LocalService::new(local.clone(), credential));
        let _terminal = crate::process_log::TerminalOwned::claim();
        grapt_tui::run_on(arguments, Some(service), runtime)
    };
    local.cancel_routes();
    let watched = watcher
        .finish()
        .map_err(|payload| {
            ended(&format!(
                "its watcher panicked ({}); see the profile's server log",
                crate::watcher::panic_text(payload.as_ref())
            ))
        })
        .and_then(|watched| watched);
    let mut failures = Vec::new();
    match watched {
        Ok(Watched { lost, stopped }) => {
            if let Some(reason) = lost {
                failures.push(format!(
                    "its prompt driver ended during coding ({reason}); restart to resume durable history"
                ));
            }
            if let Err(error) = stopped {
                failures.push(error.to_string());
            }
        }
        Err(failure) => failures.push(failure.message),
    }
    if failures.is_empty() {
        Ok(if status == ExitCode::SUCCESS { 0 } else { 1 })
    } else {
        Err(ended(&failures.join("; ")))
    }
}

/// How the watched host ended.
struct Watched {
    /// Why its prompt driver ended unasked, if it did.
    lost: Option<String>,
    stopped: Result<(), EmbedError>,
}

/// Hold `host` until the interface is done, or stop it as soon as its prompt
/// driver ends unasked.
fn watch(
    mut host: EmbeddedHost,
    done: &Receiver<()>,
    hosts: &Hosts,
    routes: &LocalHost,
) -> Watched {
    let lost = loop {
        match done.recv_timeout(WATCH_INTERVAL) {
            Err(RecvTimeoutError::Timeout) => {
                if let Some(reason) = host.driver_ended() {
                    break Some(reason.to_owned());
                }
            }
            Ok(()) | Err(RecvTimeoutError::Disconnected) => break None,
        }
    };
    // Also covers a panic in the interface or a driver ending before it.
    routes.cancel_routes();
    Watched {
        lost,
        stopped: hosts.stopped(host.shutdown(STOP_ALLOWANCE)),
    }
}

fn ended(reason: &str) -> HostFailure {
    HostFailure {
        class: ExitClass::Child,
        message: format!("embedded terminal service failed: {reason}"),
    }
}
