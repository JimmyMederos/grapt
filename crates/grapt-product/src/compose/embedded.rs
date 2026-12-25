//! An in-process owner's lifetime and the channels it speaks over. The host
//! reads no stdin, observes no signal and writes nothing to stdout or stderr:
//! readiness, an unrequested end and the final result travel to the owner,
//! and the stop request travels back. The host runs on its own thread and
//! multi-thread runtime, so it never nests inside the owner's runtime.
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use grapt_api::AuthenticatedApiService;

use crate::execution_types::StopReason;
use crate::server_composition::ServiceDriver;

/// Which composition the host thread serves.
pub(crate) enum Composition {
    /// A durable profile, elected, registered and published as `grapt-server`
    /// publishes it, so another process can attach.
    Profile(PathBuf),
    /// A volatile service over a read-only provider profile.
    Ephemeral(PathBuf),
}

/// What an owner needs to talk to a ready host in-process or over loopback.
pub(crate) struct Ready {
    pub(crate) service: AuthenticatedApiService,
    pub(crate) username: String,
    pub(crate) secret: String,
    pub(crate) endpoint: String,
}

/// A startup or shutdown refusal, already worded for an interactive user.
pub(crate) struct Refusal {
    pub(crate) contended: bool,
    pub(crate) reason: String,
}

/// What the owner is told when the prompt driver ends without being asked.
const DRIVER_ENDED: &str = "the host stopped running prompts; stop it and start it again, and keep its log if this repeats";

enum Event {
    Ready(Ready),
    /// The prompt driver ended without a stop request.
    Ended(String),
    Finished(Result<(), Refusal>),
}

/// The lifetime half the composition holds.
pub(crate) struct Control {
    stop: tokio::sync::oneshot::Receiver<()>,
    events: mpsc::SyncSender<Event>,
    staged: Option<Ready>,
    /// The host's own handle on the service it gives the owner.
    local: Ingress,
}

/// The owner's in-process way in. It closes when the host lets go of it, so a
/// host that panics cannot leave its owner waiting on a service nothing runs.
#[derive(Default)]
struct Ingress(Option<AuthenticatedApiService>);

impl Drop for Ingress {
    fn drop(&mut self) {
        if let Some(service) = &self.0 {
            service.refuse_local();
        }
    }
}

impl std::fmt::Debug for Control {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Control")
            .field("staged", &self.staged.is_some())
            .finish_non_exhaustive()
    }
}

impl Control {
    /// Hold the service until registration and readiness publication finish.
    pub(crate) fn stage(&mut self, ready: Ready) {
        self.local = Ingress(Some(ready.service.clone()));
        self.staged = Some(ready);
    }

    /// Wait for the owner's stop; a dropped owner handle is a stop too.
    pub(crate) async fn stopped(self) {
        let _stopped_or_dropped = self.stop.await;
        close(&self.local).await;
    }

    /// Hand the staged service to the owner, then serve until it stops the
    /// host. A driver that ends unasked is reported, and the host keeps the
    /// profile until the owner stops it: the owner's service shares this
    /// composition, so custody must outlast the owner's use of it. Once the
    /// owner stops the host, its in-process ingress closes before anything
    /// is released: a clone the owner kept is refused from then on.
    pub(crate) async fn serve(self, driver: Option<&mut ServiceDriver>) -> Option<String> {
        let Self {
            mut stop,
            events,
            staged,
            local,
        } = self;
        let Some(ready) = staged else {
            return Some("embedded host reached readiness without its service".to_owned());
        };
        if events.try_send(Event::Ready(ready)).is_err() {
            return Some("embedded owner stopped waiting for readiness".to_owned());
        }
        crate::diagnostics::report("service lifetime=embedded-owned-unlimited".to_owned());
        let mut asked = false;
        let refusal = match driver {
            Some(driver) => {
                let requested = async {
                    let _stopped_or_dropped = (&mut stop).await;
                    close(&local).await;
                    asked = true;
                    crate::diagnostics::report(
                        "service stopping reason=embedded-owner-stopped".to_owned(),
                    );
                    StopReason::TerminalClosed
                };
                driver
                    .run_until_shutdown(requested)
                    .await
                    .err()
                    .map(|error| error.to_string())
            }
            None => {
                let _stopped_or_dropped = (&mut stop).await;
                close(&local).await;
                asked = true;
                None
            }
        };
        if !asked {
            let reason = refusal
                .clone()
                .unwrap_or_else(|| "prompt driver ended without a stop request".to_owned());
            grapt_extensions::server_log::error(format_args!(
                "embedded host driver ended: {reason}"
            ));
            if let Some(service) = &local.0 {
                service.note_local_end(DRIVER_ENDED);
            }
            let _owner_gone = events.try_send(Event::Ended(DRIVER_ENDED.to_owned()));
            let _stopped_or_dropped = stop.await;
            close(&local).await;
        }
        refusal
    }
}

/// Refuse the owner's in-process requests from now on, after those in flight.
async fn close(local: &Ingress) {
    if let Some(service) = &local.0 {
        service.close_local().await;
    }
}

/// Why the owner did not get what it waited for.
pub(crate) enum Failure {
    Refused(Refusal),
    /// The host finished cleanly before it was ready.
    Early,
    /// The host thread ended without a result: `true` when it panicked.
    Lost(bool),
    Timeout,
}

/// The owner's half: stop the host, and receive its readiness and end.
pub(crate) struct Owner {
    stop: tokio::sync::oneshot::Sender<()>,
    events: mpsc::Receiver<Event>,
    thread: std::thread::JoinHandle<()>,
    ended: Option<String>,
    finished: Option<Result<(), Refusal>>,
}

/// Run `serve` on a dedicated host thread with the composition's half of the
/// channels, and return the owner's half.
pub(crate) fn launch(
    serve: impl FnOnce(Control) -> Result<(), Refusal> + Send + 'static,
) -> std::io::Result<Owner> {
    let (stop, receiver) = tokio::sync::oneshot::channel();
    // Ready, Ended and Finished: no send ever waits on the owner.
    let (sender, events) = mpsc::sync_channel(3);
    let control = Control {
        stop: receiver,
        events: sender.clone(),
        staged: None,
        local: Ingress::default(),
    };
    let thread = std::thread::Builder::new()
        .name("grapt-embedded-host".into())
        .spawn(move || {
            let _owner_gone = sender.try_send(Event::Finished(serve(control)));
        })?;
    Ok(Owner {
        stop,
        events,
        thread,
        ended: None,
        finished: None,
    })
}

impl Owner {
    /// Block up to `allowance` until the host is ready, or until it ends
    /// without being ready. A host still starting at the deadline loses its
    /// owner here, and stops by itself once it reaches readiness.
    pub(crate) fn wait_ready(self, allowance: Duration) -> Result<(Ready, Self), Failure> {
        match self.events.recv_timeout(allowance) {
            Ok(Event::Ready(ready)) => Ok((ready, self)),
            Ok(Event::Finished(result)) => {
                let _joined = self.thread.join();
                Err(result.err().map_or(Failure::Early, Failure::Refused))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Err(Failure::Timeout),
            Ok(Event::Ended(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(lost(self.thread))
            }
        }
    }

    /// Why the driver ended without a stop request, once it has.
    pub(crate) fn ended(&mut self) -> Option<&str> {
        if self.ended.is_none() && self.finished.is_none() {
            match self.events.try_recv() {
                Ok(Event::Ended(reason)) => self.ended = Some(reason),
                // Kept for `stop`, which reports it.
                Ok(Event::Finished(result)) => self.finished = Some(result),
                Ok(Event::Ready(_)) | Err(_) => {}
            }
        }
        self.ended.as_deref()
    }

    /// Ask the host to stop and wait up to `allowance` for its result.
    pub(crate) fn stop(self, allowance: Duration) -> Result<(), Failure> {
        // A host already ending has dropped its receiver; it still reports.
        let _host_already_ending = self.stop.send(());
        if let Some(result) = self.finished {
            let _joined = self.thread.join();
            return result.map_err(Failure::Refused);
        }
        // One deadline covers an unrequested end and the result after it.
        let deadline = tokio::time::Instant::now() + allowance;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match self.events.recv_timeout(remaining) {
                // An unrequested end precedes the result and never repeats.
                Ok(Event::Ended(_)) => continue,
                Ok(Event::Finished(result)) => {
                    let _joined = self.thread.join();
                    return result.map_err(Failure::Refused);
                }
                Ok(Event::Ready(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(lost(self.thread))
                }
                Err(mpsc::RecvTimeoutError::Timeout) => return Err(Failure::Timeout),
            }
        }
    }
}

fn lost(thread: std::thread::JoinHandle<()>) -> Failure {
    Failure::Lost(thread.join().is_err())
}
