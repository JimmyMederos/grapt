//! The launch's startup attachment on the command lane: started once the
//! lane is free, one at a time, and settled into the launch's readiness.
use super::Driver;
use crate::backend::setup;
use crate::launch::Readiness;

/// A paused startup's retry was asked and waits for, or runs on, the lane.
pub(super) const RETRYING: &str = "Retrying startup reads; draft editable";

impl Driver<'_> {
    /// Ask for a startup attachment. One already running or waiting covers
    /// it: false then, and nothing more is started.
    pub(super) fn want_startup(&mut self, plan: setup::Plan) -> bool {
        if self.startup_attaching || self.startup_wanted.is_some() {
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
        if self.startup_attaching || self.startup_wanted.is_some() {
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
            || self.startup_attaching
            || !self.closing.is_empty()
            || self.updates.quit_waiting()
        {
            return;
        }
        let Some(plan) = self.startup_wanted.take() else {
            return;
        };
        self.startup_attaching = true;
        self.lane.attach((&mut self.client, &mut self.reads), plan);
        self.settle_submissions();
    }

    /// Settle a startup attachment into the launch's readiness and status.
    /// A pause the service was only slow to cause is retried automatically.
    pub(super) fn startup_settled(&mut self, attached: setup::Attached) {
        self.startup_attaching = false;
        self.startup_answered = self.updates.minted();
        self.startup_retry = attached
            .as_ref()
            .err()
            .filter(|error| self.client.peer_mut().read_health.transient(error))
            .map(|_| tokio::time::Instant::now() + setup::RETRY_DELAY);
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
