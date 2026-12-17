//! The launch's startup attachment on the command lane: started once the
//! lane is free, one at a time, and settled into the launch's readiness.
use super::Driver;
use crate::backend::{setup, CommandId};
use crate::bridge::Bridge;
use crate::config::Config;
use crate::launch::Readiness;
use grapt_client::Client;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::time::Instant;

/// A paused startup's retry was asked and waits for, or runs on, the lane.
pub(super) const RETRYING: &str = "Retrying startup reads; draft editable";

/// Where the launch's startup attachment stands on the command lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attaching {
    /// None runs.
    No,
    /// One runs.
    Yes,
    /// One runs, and the event stream came back meanwhile. The attachment
    /// may have been refused before it did, so a refusal is retried once.
    StreamReturned,
}

/// Startup readiness, attachment plan, directory offer, and retry state.
pub(super) struct Launch {
    directory: Option<setup::Directory>,
    retry: Option<Instant>,
    /// A startup attachment to start once the command lane is free.
    wanted: Option<setup::Plan>,
    /// Whether a startup attachment runs on the command lane; another
    /// waits for it.
    attaching: Attaching,
    /// Startup reads minted below this were asked before the latest
    /// attachment settled, which answered them.
    answered: CommandId,
    readiness: Readiness,
}

impl Launch {
    pub(super) fn new(
        config: &Config,
        client: &mut Client<Bridge>,
        minted: CommandId,
    ) -> (Self, String) {
        let directory = config
            .directory
            .clone()
            .filter(|_| config.session.is_none())
            .map(setup::Directory::new);
        // The launch's Session or directory draft is attached on the command
        // lane, so a slow service never holds the loop or a quit.
        let (readiness, status, wanted) = if directory.is_some() {
            (Readiness::Unresolved, "Connected".to_owned(), None)
        } else {
            if config.session.is_some() {
                // The saved-Session attachment reads permissions after this
                // fence. Events arriving during that read retain their hint.
                client
                    .peer_mut()
                    .authority_dirty
                    .swap(false, Ordering::AcqRel);
            }
            (
                Readiness::Connecting,
                setup::loading_status(config.session.is_some()).to_owned(),
                Some(setup::plan(
                    config.session.as_ref(),
                    config.directory.as_deref(),
                )),
            )
        };
        (
            Self {
                directory,
                retry: None,
                wanted,
                attaching: Attaching::No,
                answered: minted,
                readiness,
            },
            status,
        )
    }

    pub(super) fn readiness(&self) -> Readiness {
        self.readiness
    }

    pub(super) fn attached(&self) -> bool {
        self.readiness.attached()
    }

    pub(super) fn can_submit(&self) -> bool {
        self.readiness.can_submit()
    }

    pub(super) fn awaiting_retry(&self) -> bool {
        matches!(self.readiness, Readiness::Unresolved | Readiness::Paused)
    }

    pub(super) fn already_answered(&self, id: CommandId) -> bool {
        id < self.answered
    }

    pub(super) fn directory_notice(&self) -> Option<&str> {
        self.directory.as_ref().and_then(setup::Directory::notice)
    }

    pub(super) fn directory_mut(&mut self) -> &mut Option<setup::Directory> {
        &mut self.directory
    }

    pub(super) fn enter_manual(&mut self) {
        self.readiness = Readiness::Manual;
    }

    pub(super) fn enter_unresolved(&mut self) {
        self.readiness = Readiness::Unresolved;
    }

    pub(super) fn cancel_wanted(&mut self) {
        self.wanted = None;
    }

    pub(super) fn has_retry(&self) -> bool {
        self.retry.is_some()
    }

    pub(super) fn schedule_transient_retry(&mut self, now: Instant) {
        self.retry = Some(now + setup::RETRY_DELAY);
    }

    pub(super) fn wait_retry(&self, now: Instant) -> Option<Duration> {
        (self.readiness == Readiness::Paused)
            .then(|| self.retry.map(|at| at.saturating_duration_since(now)))
            .flatten()
    }

    pub(super) fn wait_directory(&self) -> Option<Duration> {
        self.directory.as_ref().and_then(setup::Directory::wait)
    }

    pub(super) fn advance_directory(
        &mut self,
        client: &mut Client<Bridge>,
    ) -> Option<setup::Advance> {
        self.directory
            .as_mut()
            .and_then(|directory| directory.advance(client))
    }

    /// Clear retry when no longer paused; returns true when a scheduled retry
    /// deadline has arrived and been consumed.
    pub(super) fn take_due_retry(&mut self, now: Instant) -> bool {
        if self.readiness != Readiness::Paused {
            self.retry = None;
        }
        if self.retry.is_some_and(|at| at <= now) {
            self.retry = None;
            true
        } else {
            false
        }
    }

    /// Resolve a `Loading` startup state once the client has loaded enough
    /// readiness information.
    pub(super) fn resolve_loading(
        &mut self,
        client: &Client<Bridge>,
        config: &Config,
        status: &mut String,
    ) -> bool {
        let resolved = (self.readiness == Readiness::Loading)
            .then(|| crate::launch::readiness(client))
            .filter(|readiness| *readiness != Readiness::Loading);
        let Some(readiness) = resolved else {
            return false;
        };
        self.readiness = readiness;
        if *status == setup::loading_status(config.session.is_some()) {
            *status = if self.readiness == Readiness::Ready {
                "Connected".to_owned()
            } else {
                client
                    .catalog_status()
                    .unwrap_or(if config.session.is_none() {
                        "Connected; choose agent and model"
                    } else {
                        "Saved choices unavailable; choose agent/model; draft kept"
                    })
                    .to_owned()
            };
        }
        true
    }

    fn queue_plan(&mut self, plan: setup::Plan) -> bool {
        if self.attaching != Attaching::No || self.wanted.is_some() {
            return false;
        }
        self.wanted = Some(plan);
        true
    }

    fn take_wanted(&mut self) -> Option<setup::Plan> {
        if self.attaching != Attaching::No {
            return None;
        }
        let plan = self.wanted.take()?;
        self.attaching = Attaching::Yes;
        Some(plan)
    }

    fn note_stream_reconnected(&mut self) -> bool {
        if self.attaching == Attaching::Yes {
            self.attaching = Attaching::StreamReturned;
            false
        } else {
            self.attaching == Attaching::No && self.readiness == Readiness::Paused
        }
    }

    fn settle(
        &mut self,
        attached: setup::Attached,
        client: &mut Client<Bridge>,
        config: &Config,
        minted: CommandId,
    ) -> String {
        let returned = self.attaching == Attaching::StreamReturned;
        self.attaching = Attaching::No;
        self.answered = minted;
        self.retry = attached.as_ref().err().and_then(|error| {
            if returned {
                Some(Instant::now())
            } else {
                client
                    .peer_mut()
                    .read_health
                    .transient(error)
                    .then(|| Instant::now() + setup::RETRY_DELAY)
            }
        });
        let (readiness, status) = match attached {
            Ok(Readiness::Manual) if config.prompt.is_some() => (
                Readiness::Manual,
                "Seat startup paused; resolve saved choices or requests, then relaunch".to_owned(),
            ),
            Ok(Readiness::Loading) => (
                Readiness::Loading,
                setup::loading_status(config.session.is_some()).to_owned(),
            ),
            Ok(readiness) => (readiness, "Connected".to_owned()),
            Err(error) => (
                Readiness::Paused,
                setup::paused(&error, self.retry.is_some()),
            ),
        };
        self.readiness = readiness;
        status
    }
}

impl Driver<'_> {
    /// Ask for a startup attachment. One already running or waiting covers
    /// it: false then, and nothing more is started.
    pub(super) fn want_startup(&mut self, plan: setup::Plan) -> bool {
        if !self.launch.queue_plan(plan) {
            return false;
        }
        self.start_wanted();
        true
    }

    /// Retry a paused startup now. False when an attachment already runs
    /// or waits, which the retry joins.
    pub(super) fn retry_startup(&mut self) -> bool {
        // Nothing restarts under a running attachment, not even the
        // directory offer it resolved.
        if self.launch.attaching != Attaching::No || self.launch.wanted.is_some() {
            return false;
        }
        let plan = setup::plan(
            self.config.session.as_ref(),
            self.config.directory.as_deref(),
        );
        match setup::retry(&mut self.launch.directory, self.launch.readiness, plan) {
            // Said before starting: an attachment that settles at once,
            // such as one refused on a revoked attachment, has the last word.
            Some(plan) => {
                self.status = RETRYING.into();
                self.projection.mark_dirty();
                self.want_startup(plan)
            }
            None => true,
        }
    }

    /// Start the wanted attachment once the lane is free; none starts while
    /// a quit is asked or waits.
    pub(super) fn start_wanted(&mut self) {
        if !self.dispatch.can_start_startup(self.updates) {
            return;
        }
        let Some(plan) = self.launch.take_wanted() else {
            return;
        };
        self.dispatch
            .lane
            .attach((&mut self.client, &mut self.polls.reads), plan);
        self.settle_submissions();
    }

    /// Nothing pumps the client before startup attaches, so its event stream
    /// recovers here: every startup read needs a live attachment, and a
    /// paused startup retries as soon as one installs.
    pub(super) fn reconnect_unattached(&mut self) {
        match self.client.reconnect_stream() {
            Ok(true) => {
                self.projection.mark_dirty();
                if self.launch.note_stream_reconnected() {
                    self.retry_startup();
                }
            }
            Ok(false) => {}
            Err(error) => {
                // A refusal repeats on every pass; it is shown once.
                let status = format!("Service event stream unavailable: {error}");
                if self.status != status {
                    self.status = status;
                    self.projection.mark_dirty();
                }
            }
        }
    }

    /// Settle a startup attachment into the launch's readiness and status.
    /// A pause the service was only slow to cause is retried automatically.
    pub(super) fn startup_settled(&mut self, attached: setup::Attached) {
        self.status = self.launch.settle(
            attached,
            &mut self.client,
            &self.config,
            self.updates.minted(),
        );
        self.catalog.refresh_roster(&self.client);
        self.projection.mark_dirty();
    }
}
