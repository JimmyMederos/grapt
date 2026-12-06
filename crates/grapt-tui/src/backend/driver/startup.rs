//! The launch's startup attachment on the command lane: started once the
//! lane is free, one at a time, and settled into the launch's readiness.
use super::Driver;
use crate::backend::setup;
use crate::launch::Readiness;

/// A paused startup's retry was asked and waits for, or runs on, the lane.
pub(super) const RETRYING: &str = "Retrying startup reads; draft editable";

/// Where the launch's startup attachment stands on the command lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Attaching {
    /// None runs.
    No,
    /// One runs.
    Yes,
    /// One runs, and the event stream came back meanwhile. The attachment
    /// may have been refused before it did, so a refusal is retried once.
    StreamReturned,
}

impl Driver<'_> {
    /// Ask for a startup attachment. One already running or waiting covers
    /// it: false then, and nothing more is started.
    pub(super) fn want_startup(&mut self, plan: setup::Plan) -> bool {
        if self.attaching != Attaching::No || self.startup_wanted.is_some() {
            return false;
        }
        self.startup_wanted = Some(plan);
        self.start_wanted();
        true
    }

    /// Retry a paused startup now. False when an attachment already runs
    /// or waits, which the retry joins.
    pub(super) fn retry_startup(&mut self) -> bool {
        // Nothing restarts under a running attachment, not even the
        // directory offer it resolved.
        if self.attaching != Attaching::No || self.startup_wanted.is_some() {
            return false;
        }
        let plan = setup::plan(
            self.config.session.as_ref(),
            self.config.directory.as_deref(),
        );
        match setup::retry(&mut self.directory, self.startup, plan) {
            // Said before starting: an attachment that settles at once,
            // such as one refused on a revoked attachment, has the last word.
            Some(plan) => {
                self.status = RETRYING.into();
                self.publish = true;
                self.want_startup(plan)
            }
            None => true,
        }
    }

    /// Start the wanted attachment once the lane is free; none starts while
    /// a quit is asked or waits.
    pub(super) fn start_wanted(&mut self) {
        if self.lane.busy()
            || self.attaching != Attaching::No
            || !self.closing.is_empty()
            || self.updates.quit_waiting()
        {
            return;
        }
        let Some(plan) = self.startup_wanted.take() else {
            return;
        };
        self.attaching = Attaching::Yes;
        self.lane.attach((&mut self.client, &mut self.reads), plan);
        self.settle_submissions();
    }

    /// Nothing pumps the client before startup attaches, so its event stream
    /// recovers here: every startup read needs a live attachment, and a
    /// paused startup retries as soon as one installs.
    pub(super) fn reconnect_unattached(&mut self) {
        match self.client.reconnect_stream() {
            Ok(true) => {
                self.publish = true;
                if self.attaching == Attaching::Yes {
                    self.attaching = Attaching::StreamReturned;
                } else if self.attaching == Attaching::No && self.startup == Readiness::Paused {
                    self.retry_startup();
                }
            }
            Ok(false) => {}
            Err(error) => {
                // A refusal repeats on every pass; it is shown once.
                let status = format!("Service event stream unavailable: {error}");
                if self.status != status {
                    self.status = status;
                    self.publish = true;
                }
            }
        }
    }

    /// Settle a startup attachment into the launch's readiness and status.
    /// A pause the service was only slow to cause is retried automatically.
    pub(super) fn startup_settled(&mut self, attached: setup::Attached) {
        let returned = self.attaching == Attaching::StreamReturned;
        self.attaching = Attaching::No;
        self.startup_answered = self.updates.minted();
        self.startup_retry = attached.as_ref().err().and_then(|error| {
            if returned {
                Some(tokio::time::Instant::now())
            } else {
                self.client
                    .peer_mut()
                    .read_health
                    .transient(error)
                    .then(|| tokio::time::Instant::now() + setup::RETRY_DELAY)
            }
        });
        (self.startup, self.status) = match attached {
            Ok(Readiness::Manual) if self.config.prompt.is_some() => (
                Readiness::Manual,
                "Seat startup paused; resolve saved choices or requests, then relaunch".to_owned(),
            ),
            Ok(Readiness::Loading) => (
                Readiness::Loading,
                setup::loading_status(self.config.session.is_some()).to_owned(),
            ),
            Ok(readiness) => (readiness, "Connected".to_owned()),
            Err(error) => (
                Readiness::Paused,
                setup::paused(&error, self.startup_retry.is_some()),
            ),
        };
        self.roster = setup::roster(&self.client);
        self.publish = true;
    }
}
