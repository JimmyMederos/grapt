//! Every embedded host this process starts, and every thread that starts one
//! or runs an interface over one.
//!
//! A host is kept here from the moment its start returns, on the thread that
//! started it, until one of these threads or the final drain stops it. No
//! host is ever held by, or dropped on, a runtime worker: callers get a
//! [`Ticket`], which holds none. The drain joins every thread first, so a
//! start the command line stopped waiting for is still stopped before the
//! process exits.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use grapt_api::AuthenticatedApiService;
use grapt_cli::{ExitClass, HostFailure};
use grapt_client::http::BasicCredential;
use grapt_product::embed::{self, EmbedError, EmbeddedHost};

#[derive(Debug)]
pub(crate) enum DrainError {
    RegistryPoisoned,
    Failures(Vec<HostDrainFailure>),
}

#[derive(Debug)]
pub(crate) enum HostDrainFailure {
    ThreadPanicked,
    Shutdown(EmbedError),
}

impl std::fmt::Display for DrainError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RegistryPoisoned => formatter.write_str(
                "a panic left the embedded hosts unstoppable; each releases its profile when this process exits, so check its server log before restarting",
            ),
            Self::Failures(failures) => {
                for (index, failure) in failures.iter().enumerate() {
                    if index != 0 {
                        formatter.write_str("; ")?;
                    }
                    match failure {
                        HostDrainFailure::ThreadPanicked => {
                            formatter.write_str("an embedded host thread panicked; see the server log")?;
                        }
                        HostDrainFailure::Shutdown(error) => write!(formatter, "{error}")?,
                    }
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for DrainError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::RegistryPoisoned => None,
            Self::Failures(failures) => failures.iter().find_map(|failure| match failure {
                HostDrainFailure::ThreadPanicked => None,
                HostDrainFailure::Shutdown(error) => Some(error as &dyn std::error::Error),
            }),
        }
    }
}

/// How long a host may take to drain and release its profile.
pub(crate) const STOP_ALLOWANCE: Duration = embed::DROP_STOP_ALLOWANCE;

/// A kept host's name in this registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HostId(u64);

/// What a started host's clients need. It holds no host.
pub(crate) struct Ticket {
    pub(crate) id: HostId,
    pub(crate) service: AuthenticatedApiService,
    pub(crate) credential: BasicCredential,
}

#[derive(Debug, Default)]
pub(crate) struct Hosts {
    state: Mutex<State>,
    /// Set once a host may still run on a thread nothing waits for: its
    /// start or stop outlived its allowance, or its thread panicked.
    detached: AtomicBool,
}

#[derive(Debug, Default)]
struct State {
    hosts: Vec<(HostId, EmbeddedHost)>,
    threads: Vec<JoinHandle<()>>,
    next: u64,
}

impl Hosts {
    /// Pure command-line output never started a service or a worker. A
    /// poisoned registry or detached worker still needs normal teardown.
    pub(crate) fn is_idle(&self) -> bool {
        !self.detached()
            && self
                .state
                .try_lock()
                .is_ok_and(|state| state.hosts.is_empty() && state.threads.is_empty())
    }

    /// Run `start` on a thread of its own and keep the host it returns.
    pub(crate) async fn start<S>(self: &Arc<Self>, start: S) -> Result<Ticket, HostFailure>
    where
        S: FnOnce() -> Result<EmbeddedHost, EmbedError> + Send + 'static,
    {
        let hosts = Arc::clone(self);
        self.on_own_thread("embedded host start", move || {
            let host = start().map_err(|error| {
                if matches!(error, EmbedError::StartTimeout(_)) {
                    hosts.detach();
                }
                refused(error)
            })?;
            let service = host.service().clone();
            let credential = crate::client::credential(&host);
            let id = hosts.keep(host)?;
            Ok(Ticket {
                id,
                service,
                credential: credential?,
            })
        })
        .await?
    }

    /// The kept host `id`, now the caller's to stop. Call it off the runtime.
    pub(crate) fn take(&self, id: HostId) -> Option<EmbeddedHost> {
        let mut state = self.state.lock().ok()?;
        let index = state.hosts.iter().position(|(kept, _)| *kept == id)?;
        Some(state.hosts.swap_remove(index).1)
    }

    /// `work`'s result, run on a thread the drain joins.
    pub(crate) async fn on_own_thread<T, W>(&self, name: &str, work: W) -> Result<T, HostFailure>
    where
        T: Send + 'static,
        W: FnOnce() -> T + Send + 'static,
    {
        let (thread, answer) = spawn(name, work)?;
        // Registered before any await, so even a caller dropped at once
        // leaves the thread to the drain.
        if let Ok(mut state) = self.state.lock() {
            state.threads.push(thread);
        } else {
            self.detach();
        }
        answer.await.map_err(|_| panicked(name))
    }

    /// Join every thread, then stop every kept host. How many hosts it
    /// stopped. Call it off the runtime, once the command has ended.
    pub(crate) fn drain(&self) -> Result<usize, DrainError> {
        let unstoppable = || {
            self.detach();
            DrainError::RegistryPoisoned
        };
        let mut failures = Vec::new();
        loop {
            let threads =
                std::mem::take(&mut self.state.lock().map_err(|_| unstoppable())?.threads);
            if threads.is_empty() {
                break;
            }
            for thread in threads {
                if thread.join().is_err() {
                    self.detach();
                    failures.push(HostDrainFailure::ThreadPanicked);
                }
            }
        }
        let hosts = std::mem::take(&mut self.state.lock().map_err(|_| unstoppable())?.hosts);
        let stopped = hosts.len();
        failures.extend(
            hosts
                .into_iter()
                .filter_map(|(_, host)| self.stopped(host.shutdown(STOP_ALLOWANCE)).err())
                .map(HostDrainFailure::Shutdown),
        );
        if failures.is_empty() {
            Ok(stopped)
        } else {
            Err(DrainError::Failures(failures))
        }
    }

    /// `stopped`, a host's stop, noting a stop that outlived its allowance.
    pub(crate) fn stopped(&self, stopped: Result<(), EmbedError>) -> Result<(), EmbedError> {
        if matches!(stopped, Err(EmbedError::StopTimeout(_))) {
            self.detach();
        }
        stopped
    }

    /// Whether a host may still run on a thread nothing waits for.
    pub(crate) fn detached(&self) -> bool {
        self.detached.load(Ordering::Acquire)
    }

    pub(crate) fn detach(&self) {
        self.detached.store(true, Ordering::Release);
    }

    /// Keep `host`. Called only on this registry's threads: should a panic
    /// have poisoned the registry, `host` is dropped here, which stops it.
    fn keep(&self, host: EmbeddedHost) -> Result<HostId, HostFailure> {
        let mut state = self.state.lock().map_err(|_| HostFailure {
            class: ExitClass::Child,
            message: "a panic left the embedded hosts unkept; the new host stopped, so retry"
                .to_owned(),
        })?;
        let id = HostId(state.next);
        state.next += 1;
        state.hosts.push((id, host));
        Ok(id)
    }
}

/// `work` on a new thread, with its answer. Should the thread not start,
/// `work` is dropped here: it must hold no host.
pub(crate) fn spawn<T, W>(
    name: &str,
    work: W,
) -> Result<(JoinHandle<()>, tokio::sync::oneshot::Receiver<T>), HostFailure>
where
    T: Send + 'static,
    W: FnOnce() -> T + Send + 'static,
{
    let (result, answer) = tokio::sync::oneshot::channel();
    let thread = std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            // A caller that stopped waiting gets nothing; the result, which
            // holds no host, is dropped here instead.
            if let Err(unclaimed) = result.send(work()) {
                drop(unclaimed);
            }
        })
        .map_err(|error| HostFailure {
            class: ExitClass::Child,
            message: format!(
                "{name} thread could not start: {:?}; free system resources and retry",
                error.kind()
            ),
        })?;
    Ok((thread, answer))
}

pub(crate) fn panicked(name: &str) -> HostFailure {
    HostFailure {
        class: ExitClass::Child,
        message: format!("{name} thread panicked; see the server log"),
    }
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

#[cfg(test)]
pub(crate) mod tests;
