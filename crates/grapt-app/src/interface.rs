//! The terminal interface over the terminal's embedded host, and that host's
//! stop once the interface ends or its service fails under it.
//!
//! The interface owns its own thread and the terminal for its whole run. Its
//! in-process connections are served on a multi-thread runtime of their own,
//! since the service's routes may hand off their worker while they commit.
//! A watcher owns the host meanwhile: should the host's prompt driver end
//! unasked, it stops the host at once, so the interface reports the loss
//! rather than waiting on a service that runs nothing.
use std::ffi::OsString;
use std::process::ExitCode;
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

use grapt_api::{AuthenticatedApiService, LocalHost};
use grapt_cli::{ApiClient, ExitClass, HostFailure, HostFuture, HostedTerminal};
use grapt_client_transport::http::BasicCredential;
use grapt_product::embed::{EmbedError, EmbeddedHost};
use grapt_tui::service::LocalService;

use crate::started::{Started, STOP_ALLOWANCE};

/// Threads serving the interface's connections: one for its commands, one
/// for its events.
const CONNECTION_WORKERS: usize = 2;

/// How often the watcher asks whether the host's prompt driver ended.
const WATCH_INTERVAL: Duration = Duration::from_millis(250);

/// A started terminal host waiting for its interface.
pub(crate) struct Interface {
    host: Kept,
    credential: BasicCredential,
}

impl Interface {
    pub(crate) fn new(host: EmbeddedHost, started: Arc<Started>) -> Result<Self, HostFailure> {
        let credential = crate::client::credential(&host);
        let host = Kept {
            host: Some(host),
            started,
        };
        Ok(Self {
            credential: credential?,
            host,
        })
    }
}

/// A host whose owner may be dropped anywhere, a runtime worker included:
/// dropped still holding it, it leaves the host to be stopped with the
/// command's, never here.
struct Kept {
    host: Option<EmbeddedHost>,
    started: Arc<Started>,
}

impl Drop for Kept {
    fn drop(&mut self) {
        if let Some(host) = self.host.take() {
            self.started.keep(host);
        }
    }
}

impl HostedTerminal for Interface {
    fn client(&self) -> Result<ApiClient, HostFailure> {
        let host = self
            .host
            .host
            .as_ref()
            .ok_or_else(|| ended("its interface already ran"))?;
        crate::client::client(host, self.credential.clone())
    }

    fn run(
        self: Box<Self>,
        arguments: Vec<OsString>,
    ) -> HostFuture<'static, Result<u8, HostFailure>> {
        let Self { host, credential } = *self;
        Box::pin(async move {
            // Should the thread not start, `host` is dropped here unrun and
            // stops with the command's hosts.
            crate::own_thread::run("terminal interface", move || {
                interface(host, credential, arguments)
            })
            .await?
        })
    }
}

/// Run the interface over `host`, then stop the host. The interface's
/// status, or every reason the service failed under it.
fn interface(
    mut kept: Kept,
    credential: BasicCredential,
    arguments: Vec<OsString>,
) -> Result<u8, HostFailure> {
    let host = kept
        .host
        .take()
        .ok_or_else(|| ended("its interface already ran"))?;
    let service = host.service().clone();
    let (interface_done, done) = sync_channel::<()>(1);
    // A watcher that cannot start drops `host` on this thread, which stops it.
    let watcher = std::thread::Builder::new()
        .name("embedded host watch".to_owned())
        .spawn(move || watch(host, &done))
        .map_err(|error| {
            ended(&format!(
                "its watcher could not start: {:?}; free system resources and retry",
                error.kind()
            ))
        })?;
    let status = serve_interface(service, credential, arguments);
    drop(interface_done);
    let watched = watcher
        .join()
        .map_err(|_| ended("its watcher panicked; see the profile's server log"));
    let mut failures = Vec::new();
    let status = status
        .map_err(|failure| failures.push(failure.message))
        .ok();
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
    match status {
        Some(status) if failures.is_empty() => Ok(if status == ExitCode::SUCCESS { 0 } else { 1 }),
        _ => Err(ended(&failures.join("; "))),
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
fn watch(mut host: EmbeddedHost, done: &Receiver<()>) -> Watched {
    loop {
        match done.recv_timeout(WATCH_INTERVAL) {
            Err(RecvTimeoutError::Timeout) => {
                if let Some(reason) = host.driver_ended().map(str::to_owned) {
                    return Watched {
                        lost: Some(reason),
                        stopped: host.shutdown(STOP_ALLOWANCE),
                    };
                }
            }
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                return Watched {
                    lost: None,
                    stopped: host.shutdown(STOP_ALLOWANCE),
                };
            }
        }
    }
}

fn serve_interface(
    service: AuthenticatedApiService,
    credential: BasicCredential,
    arguments: Vec<OsString>,
) -> Result<ExitCode, HostFailure> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(CONNECTION_WORKERS)
        .thread_name("grapt-interface-connections")
        .enable_all()
        .build()
        .map_err(|error| {
            ended(&format!(
                "its interface connections cannot start: {:?}; free system resources and retry",
                error.kind()
            ))
        })?;
    let local = LocalHost::on(service, runtime.handle().clone());
    let service = Arc::new(LocalService::new(local, credential));
    let status = grapt_tui::run_with_service(arguments, service);
    // A route that never returns must not hold the host's stop.
    runtime.shutdown_timeout(STOP_ALLOWANCE);
    Ok(status)
}

fn ended(reason: &str) -> HostFailure {
    HostFailure {
        class: ExitClass::Child,
        message: format!("embedded terminal service failed: {reason}"),
    }
}
