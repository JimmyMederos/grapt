//! An optional StateEngine seat: when the user's own configuration names one,
//! committed session events become the seat's busy and idle reports and its
//! published turns. Nothing here starts, and no connection is attempted, when
//! no seat is configured.
//!
//! Turn execution never waits on StateEngine. One thread reads the event hub
//! and another owns the IPC connection, reconnecting after a refusal, a
//! disconnect or a host restart. The seat's busy or idle state is shared
//! between them, so it is never lost; turns travel on a bounded queue, and a
//! full queue drops a turn and says so, never blocking the hub. A third
//! thread follows the seat's mail notices and wakes the Sessions bound to
//! the seat ([`mail`], [`wake`]). Dropping the [`Seat`] stops every thread
//! after a last idle report, waiting at most [`STOP_WAIT`] for it.
use grapt_api::{DogfoodEventHub, DogfoodEventSubscription, SealedPrincipal, SseError};
use grapt_stateengine_ipc::{AgentId, AgentSelector};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::sync::mpsc::{self, error::TrySendError};

mod config;
mod ipc;
mod mail;
mod publisher;
mod turns;
mod wake;

use config::SeatConfig;
use publisher::{Command, Desired, Publisher};
use turns::{Report, Tracker};

/// Commands waiting for the publisher; more are dropped and reported.
const QUEUE: usize = 64;
/// The longest a stopping service waits for the seat's last report.
const STOP_WAIT: Duration = Duration::from_millis(3200);
/// Allow an authenticated reconnect, leaving time for thread teardown.
const FINAL_IDLE_BUDGET: Duration = Duration::from_secs(3);
/// Waits before subscribing again while the hub has no subscriber room.
const FIRST_RESUBSCRIBE: Duration = Duration::from_millis(100);
const LAST_RESUBSCRIBE: Duration = Duration::from_secs(30);
/// Why mail notices wake nothing.
const NO_SESSIONS: &str = "this service cannot run Sessions, so mail notices will not wake them";
/// How often mail waits to learn the seat's agent from its first report.
const AGENT_POLL: Duration = Duration::from_millis(250);

/// What the seat wakes Sessions with: the service's application and the
/// principal the service authenticated.
pub(crate) type WakeWith = (Arc<super::ServerApplication>, SealedPrincipal);
/// The seat's view of [`WakeWith`]: `None` while the service waits for its
/// first provider connection, and closed if it never gets one.
pub(crate) type WakeTarget = tokio::sync::watch::Receiver<Option<WakeWith>>;

/// The running seat. Dropping it stops reporting.
pub(crate) struct Seat {
    stop: Arc<Stop>,
    threads: Vec<JoinHandle<()>>,
    /// Disconnects once every thread has ended: each holds a sender.
    ended: Receiver<()>,
}

/// Start the seat when the user's configuration under `service_root` names one.
/// With `wake`, mail notices wake the Sessions bound to the seat as soon as
/// the service can run them; without it the seat only reports.
pub(crate) fn install(
    hub: &Arc<DogfoodEventHub>,
    service_root: &Path,
    wake: Option<WakeTarget>,
) -> Option<Seat> {
    let config = match config::read(service_root) {
        Ok(Some(config)) => config,
        Ok(None) => return None,
        Err(reason) => {
            warn("config-unusable", &reason);
            return None;
        }
    };
    let desired = Arc::new(Desired::default());
    let (commands, received) = mpsc::channel(QUEUE);
    let (ending, ended) = channel();
    let agent = Arc::new(OnceLock::new());
    if let AgentSelector::Id(id) = &config.agent {
        let _named = agent.set(id.clone());
    }
    let stop = Arc::new(Stop::default());
    let runtime = tokio::runtime::Handle::try_current();
    let mail = match (wake, runtime) {
        (Some(target), Ok(runtime)) => {
            let mail = Mail {
                config: config.clone(),
                agent: Arc::clone(&agent),
                target,
                runtime,
            };
            match spawn_mail(mail, Arc::clone(&stop), ending.clone()) {
                Ok(mail) => Some(mail),
                Err(error) => {
                    warn("mail-unavailable", &error.to_string());
                    None
                }
            }
        }
        (None, _) => {
            warn("mail-unavailable", NO_SESSIONS);
            None
        }
        (Some(_), Err(_)) => {
            warn("mail-unavailable", "the service runtime is unavailable");
            None
        }
    };
    let publisher = spawn_publisher(
        config,
        agent,
        Arc::clone(&desired),
        received,
        Arc::clone(&stop),
        ending.clone(),
    );
    let publisher = match publisher {
        Ok(publisher) => publisher,
        Err(error) => {
            warn("publisher-unavailable", &error.to_string());
            stop.stop();
            return None;
        }
    };
    let (hub, observer_stop) = (Arc::clone(hub), Arc::clone(&stop));
    let observer = std::thread::Builder::new()
        .name("grapt-stateengine-seat-events".into())
        .spawn(move || {
            let _ending = ending;
            observe(&hub, &observer_stop, &desired, &commands);
        });
    let mut threads = vec![publisher];
    threads.extend(mail);
    match observer {
        Ok(observer) => threads.push(observer),
        Err(error) => warn("observer-unavailable", &error.to_string()),
    }
    Some(Seat {
        stop,
        threads,
        ended,
    })
}

impl Drop for Seat {
    fn drop(&mut self) {
        self.stop.stop();
        match self.ended.recv_timeout(STOP_WAIT) {
            Err(RecvTimeoutError::Disconnected) => {
                for thread in self.threads.drain(..) {
                    if thread.join().is_err() {
                        warn("thread-panicked", "a seat thread ended abnormally");
                    }
                }
            }
            // A host that does not answer cannot hold the service: the
            // threads are left to end on their own.
            Ok(()) | Err(RecvTimeoutError::Timeout) => {
                warn("stop-timeout", "the seat's last report did not finish");
            }
        }
    }
}

/// Whether the seat is stopping, and the subscription to end when it does.
/// No lock is held while the hub subscribes or hydrates, so stopping never
/// waits on the hub.
#[derive(Default)]
struct Stop {
    stopped: AtomicBool,
    current: Mutex<Option<Arc<DogfoodEventSubscription>>>,
    /// Held only while waiting for subscriber room.
    pause: Mutex<()>,
    changed: Condvar,
    /// Wakes the mail and publisher threads.
    stopping: tokio::sync::Notify,
}

impl Stop {
    fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(subscription) = self.current().take() {
            subscription.cancel();
        }
        let _paused = self.pause.lock().unwrap_or_else(PoisonError::into_inner);
        self.changed.notify_all();
        self.stopping.notify_waiters();
    }

    /// Return once the seat is stopping.
    async fn until_stopped(&self) {
        loop {
            let notified = self.stopping.notified();
            tokio::pin!(notified);
            // Registered before the check, so a stop between them still wakes it.
            notified.as_mut().enable();
            if self.stopped() {
                return;
            }
            notified.await;
        }
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    fn current(&self) -> MutexGuard<'_, Option<Arc<DogfoodEventSubscription>>> {
        self.current.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A new subscription, or `None` once the seat is stopping. A hub with
    /// no subscriber room is asked again, later each time.
    fn subscribe(&self, hub: &DogfoodEventHub) -> Option<Arc<DogfoodEventSubscription>> {
        let mut wait = FIRST_RESUBSCRIBE;
        while !self.stopped() {
            match hub.subscribe_host() {
                Ok(subscription) => {
                    let subscription = Arc::new(subscription);
                    let mut current = self.current();
                    // Checked under the lock `stop` takes after setting it.
                    if self.stopped() {
                        subscription.cancel();
                        return None;
                    }
                    *current = Some(Arc::clone(&subscription));
                    return Some(subscription);
                }
                // No room yet, or a snapshot too large to queue whole: both
                // can pass, so ask again later.
                Err(error @ (SseError::SubscriberBound | SseError::SubscriberOverflow)) => {
                    if wait == FIRST_RESUBSCRIBE {
                        warn("subscription-deferred", &error.to_string());
                    }
                    self.pause(wait);
                    wait = (wait * 2).min(LAST_RESUBSCRIBE);
                }
                Err(error) => {
                    warn("subscription-unavailable", &error.to_string());
                    return None;
                }
            }
        }
        None
    }

    /// Wait up to `wait`, or until the seat stops.
    fn pause(&self, wait: Duration) {
        let paused = self.pause.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.stopped() {
            let _woken = self.changed.wait_timeout(paused, wait);
        }
    }
}

fn spawn_publisher(
    config: SeatConfig,
    agent: Arc<OnceLock<AgentId>>,
    desired: Arc<Desired>,
    mut received: mpsc::Receiver<Command>,
    stop: Arc<Stop>,
    ending: Sender<()>,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("grapt-stateengine-seat".into())
        .spawn(move || {
            let _ending = ending;
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => return warn("runtime-unavailable", &error.to_string()),
            };
            let mut publisher = Publisher::new(ipc::IpcSeatHost::new(config, agent), desired);
            runtime.block_on(async {
                let mut turn_unconfirmed = false;
                tokio::select! {
                    biased;
                    () = stop.until_stopped() => {}
                    () = async {
                        loop {
                            let command = match publisher.retry_in() {
                                None => received.recv().await,
                                Some(wait) => tokio::select! {
                                    biased;
                                    command = received.recv() => command,
                                    () = tokio::time::sleep(wait) => Some(Command::Reconcile),
                                },
                            };
                            let Some(command) = command else { break };
                            turn_unconfirmed = matches!(command, Command::Turn(_));
                            publisher.apply(command).await;
                            turn_unconfirmed = false;
                        }
                    } => {}
                }
                // Closing the queue fixes the set of accepted commands before counting
                // them. A canceled exchange may already have reached the host.
                received.close();
                let mut queued_turns = 0;
                while let Some(command) = received.recv().await {
                    if matches!(command, Command::Turn(_)) {
                        queued_turns += 1;
                    }
                }
                if turn_unconfirmed || queued_turns > 0 {
                    warn(
                        "turns-at-stop",
                        &format!(
                            "{} active turn(s) unconfirmed, {queued_turns} queued turn(s) not sent",
                            u8::from(turn_unconfirmed),
                        ),
                    );
                }
                match tokio::time::timeout(FINAL_IDLE_BUDGET, publisher.finish()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(reason)) => warn("final-idle-unconfirmed", &reason),
                    Err(_) => warn("final-idle-unconfirmed", "the final Idle reply timed out"),
                }
            });
            // A stalled endpoint read must not hold this thread's exit.
            runtime.shutdown_background();
        })
}

/// Follow the seat's mail until it stops, on a runtime of this thread's own.
fn spawn_mail(mail: Mail, stop: Arc<Stop>, ending: Sender<()>) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("grapt-stateengine-seat-mail".into())
        .spawn(move || {
            let _ending = ending;
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => return warn("mail-runtime-unavailable", &error.to_string()),
            };
            runtime.block_on(async {
                tokio::select! {
                    () = stop.until_stopped() => {}
                    () = follow_mail(mail) => {}
                }
            });
            // A stalled endpoint read must not hold this thread's exit.
            runtime.shutdown_background();
        })
}

/// What the mail thread needs to follow the seat's notices.
struct Mail {
    config: SeatConfig,
    agent: Arc<OnceLock<AgentId>>,
    target: WakeTarget,
    /// The service's runtime, where wakes run.
    runtime: tokio::runtime::Handle,
}

/// Once the service can run Sessions and the seat's agent is known, wake
/// its bound Sessions for each notice.
async fn follow_mail(mut mail: Mail) {
    let wake = match mail.target.wait_for(Option::is_some).await {
        Ok(ready) => ready.as_ref().map(|(application, principal)| {
            wake::MailWake::new(
                Arc::clone(application),
                principal.clone(),
                mail.runtime.clone(),
                mail.config.project.0.clone(),
            )
        }),
        Err(_) => None,
    };
    let Some(wake) = wake else {
        return warn("mail-unavailable", NO_SESSIONS);
    };
    let agent = loop {
        if let Some(agent) = mail.agent.get() {
            break agent.clone();
        }
        tokio::time::sleep(AGENT_POLL).await;
    };
    mail::run(&mut ipc::IpcMailSource::new(mail.config), &wake, &agent).await;
}

/// Feed committed events to the publisher until the seat stops. A hub
/// reconciliation ends a subscription in the ordinary course, and so does an
/// overflow; the next subscription restates which sessions are busy before
/// its first live frame, and only then is the seat's state decided again.
fn observe(
    hub: &DogfoodEventHub,
    stop: &Stop,
    desired: &Desired,
    commands: &mpsc::Sender<Command>,
) {
    let mut dropped = false;
    while let Some(subscription) = stop.subscribe(hub) {
        let mut tracker = Tracker::default();
        // `server.connected`, then the frames that restate current state.
        let mut restating = subscription.hydration_frames() + 1;
        loop {
            let frame = match subscription.next_frame() {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(error) => {
                    warn("subscription-lost", &error.to_string());
                    break;
                }
            };
            let report = tracker.observe(&frame);
            if restating > 0 {
                restating -= 1;
                if restating == 0 {
                    desired.set(tracker.activity());
                    let _ = commands.try_send(Command::Reconcile);
                }
                continue;
            }
            let command = match report {
                Some(Report::Activity(state)) => {
                    desired.set(state);
                    Command::Reconcile
                }
                Some(Report::Turn(turn)) => Command::Turn(turn),
                None => continue,
            };
            match commands.try_send(command) {
                Ok(()) => dropped = false,
                // A full queue already holds work, so the publisher still
                // wakes and reconciles; only a turn is lost.
                Err(TrySendError::Full(Command::Turn(_))) if !dropped => {
                    dropped = true;
                    warn("queue-full", "a seat turn was dropped");
                }
                Err(TrySendError::Full(_)) => {}
                Err(TrySendError::Closed(command)) => {
                    if matches!(command, Command::Turn(_)) {
                        warn("queue-closed", "a seat turn was not queued during shutdown");
                    }
                    return;
                }
            }
        }
    }
    // Stopping: the service runs no more turns.
    desired.set(grapt_stateengine_ipc::Activity::Idle);
}

fn warn(reason: &str, detail: &str) {
    crate::server_log::warn(format!(
        "stateengine seat warning reason={reason} detail={detail}"
    ));
}

#[cfg(test)]
mod tests;
