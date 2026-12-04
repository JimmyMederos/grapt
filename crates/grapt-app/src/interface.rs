//! The terminal interface over the terminal's embedded host, and that host's
//! stop once the interface ends.
//!
//! The interface owns its own thread and the terminal for its whole run. Its
//! in-process connections are served on a multi-thread runtime of their own,
//! since the service's routes may hand off their worker while they commit.
use std::ffi::OsString;
use std::process::ExitCode;
use std::sync::Arc;

use grapt_api::LocalHost;
use grapt_cli::{ApiClient, ExitClass, HostFailure, HostFuture, HostedTerminal};
use grapt_client_transport::http::BasicCredential;
use grapt_product::embed::EmbeddedHost;
use grapt_tui::service::LocalService;

use crate::host::{Started, STOP_ALLOWANCE};

/// Threads serving the interface's connections: one for its commands, one
/// for its events.
const CONNECTION_WORKERS: usize = 2;

/// A started terminal host waiting for its interface. Dropped unrun, it
/// leaves its host to be stopped with the command's.
pub(crate) struct Interface {
    host: Option<EmbeddedHost>,
    credential: BasicCredential,
    started: Arc<Started>,
}

impl Interface {
    pub(crate) fn new(host: EmbeddedHost, started: Arc<Started>) -> Result<Self, HostFailure> {
        match crate::host::credential(&host) {
            Ok(credential) => Ok(Self {
                host: Some(host),
                credential,
                started,
            }),
            Err(failure) => {
                started.keep(host);
                Err(failure)
            }
        }
    }
}

impl Drop for Interface {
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
            .as_ref()
            .ok_or_else(|| ended("its interface already ran"))?;
        crate::host::client(host, self.credential.clone())
    }

    fn run(
        mut self: Box<Self>,
        arguments: Vec<OsString>,
    ) -> HostFuture<'static, Result<u8, HostFailure>> {
        let host = self.host.take();
        let credential = self.credential.clone();
        Box::pin(async move {
            let host = host.ok_or_else(|| ended("its interface already ran"))?;
            crate::own_thread::run("terminal interface", move || {
                interface(host, credential, arguments)
            })
            .await?
        })
    }
}

/// Run the interface over `host`, then stop the host. The interface's
/// status, or why the service failed under it.
fn interface(
    mut host: EmbeddedHost,
    credential: BasicCredential,
    arguments: Vec<OsString>,
) -> Result<u8, HostFailure> {
    let status = serve_interface(&host, credential, arguments);
    let lost = host.driver_ended().map(str::to_owned);
    let stopped = host.shutdown(STOP_ALLOWANCE);
    let status = status?;
    if let Some(reason) = lost {
        return Err(ended(&format!(
            "its prompt driver ended during coding ({reason}); restart to resume durable history"
        )));
    }
    stopped.map_err(|error| ended(&error.to_string()))?;
    Ok(if status == ExitCode::SUCCESS { 0 } else { 1 })
}

fn serve_interface(
    host: &EmbeddedHost,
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
    let local = LocalHost::on(host.service().clone(), runtime.handle().clone());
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
