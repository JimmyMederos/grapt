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
    let session = InterfaceSession::start(hosts, id, service, runtime.clone())?;
    let status = session.run(credential, arguments, runtime);
    session.finish(status)
}

/// Keep the route scope and the thread that drains its host together.
/// The interface can exit normally, unwind, or lose its host first.
struct InterfaceSession {
    local: LocalHost,
    watcher: Watcher<Result<Watched, HostFailure>>,
}

impl InterfaceSession {
    fn start(
        hosts: Arc<Hosts>,
        id: HostId,
        service: AuthenticatedApiService,
        runtime: tokio::runtime::Handle,
    ) -> Result<Self, HostFailure> {
        // The watcher takes the host from the registry only once it runs:
        // should it not start, the host stays kept for the drain. Once started,
        // it is joined however this returns, a panic in the interface included,
        // so the host has stopped by then.
        let local = LocalHost::scoped(service, runtime);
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
        Ok(Self { local, watcher })
    }

    fn run(
        &self,
        credential: BasicCredential,
        arguments: Vec<OsString>,
        runtime: tokio::runtime::Handle,
    ) -> ExitCode {
        let service = Arc::new(LocalService::new(self.local.clone(), credential));
        let _terminal = crate::process_log::TerminalOwned::claim();
        grapt_tui::run_on(arguments, Some(service), runtime)
    }

    fn finish(self, status: ExitCode) -> Result<u8, HostFailure> {
        // Stop accepting work and wake every outstanding route before
        // signalling the watcher, whose host waits on local ingress.
        self.local.cancel_routes();
        let watched = self
            .watcher
            .finish()
            .map_err(|payload| {
                ended(&format!(
                    "its watcher panicked ({}); see the profile's server log",
                    crate::watcher::panic_text(payload.as_ref())
                ))
            })
            .and_then(|result| result)
            .map_err(|failure| ended(&failure.message))?;
        watched.result(status)
    }
}

/// How the watched host ended.
struct Watched {
    /// Why its prompt driver ended unasked, if it did.
    lost: Option<String>,
    stopped: Result<(), EmbedError>,
}

impl Watched {
    fn result(self, status: ExitCode) -> Result<u8, HostFailure> {
        let mut failures = Vec::new();
        if let Some(reason) = self.lost {
            failures.push(format!(
                "its prompt driver ended during coding ({reason}); restart to resume durable history"
            ));
        }
        if let Err(error) = self.stopped {
            failures.push(error.to_string());
        }
        if failures.is_empty() {
            Ok(u8::from(status != ExitCode::SUCCESS))
        } else {
            Err(ended(&failures.join("; ")))
        }
    }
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

#[test]
fn cancel_before_watcher_drain() -> Result<(), Box<dyn std::error::Error>> {
    use grapt_api::{LocalError, LocalOpen, LocalRequest, StreamRead};
    use grapt_product::embed::{start, EmbedMode};
    crate::hosts::tests::scenario("interface::cancel_before_watcher_drain", |base| {
        let root = base.join("profile");
        let host = start(EmbedMode::Profile { root }, STOP_ALLOWANCE)?;
        let rt = tokio::runtime::Runtime::new()?;
        let local = LocalHost::scoped(host.service().clone(), rt.handle().clone());
        let credential = crate::client::credential(&host).map_err(|e| e.message)?;
        let request = credential.authorize(LocalRequest::new("GET", "/api/event?positions=1"));
        // Keep the event route open with a single unread chunk. No terminal
        // worker cancels it on our behalf.
        let stream =
            local.open_stream(request.clone(), STOP_ALLOWANCE, std::num::NonZeroUsize::MIN)?;
        let LocalOpen::Stream(mut stream) = stream else {
            return Err("event route refused".into());
        };
        let peer = local.clone();
        let watcher = Watcher::spawn("watch test host", move |done| {
            let _ = done.recv();
            let admission = peer.start_exchange(request, 1);
            assert!(matches!(admission, Err(LocalError::Dropped)));
            let drained = rt.block_on(async {
                tokio::time::timeout(STOP_ALLOWANCE, async {
                    while let StreamRead::Chunk(_) = stream.next().await {}
                })
                .await
            });
            assert!(drained.is_ok(), "event stream still held at shutdown");
            Ok(watch(host, done, &Hosts::default(), &peer))
        })?;
        let session = InterfaceSession { local, watcher };
        assert_eq!(session.finish(ExitCode::SUCCESS), Ok(0));
        Ok(())
    })
}
