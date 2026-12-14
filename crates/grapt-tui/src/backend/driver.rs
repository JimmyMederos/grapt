//! Drives the client connection, command lane and bounded update handoff.
mod commands;
mod projection;
mod startup;
use super::{
    catalog::CatalogRefresh,
    closing, command_lane, diff_labels, family, first_prompt, followups, forms, git_branch, idle,
    import, interrupt, pages, reads,
    rows::RowSync,
    setup, user_shell,
    view::{Failure, Ledger},
    Backend, Command, CommandId, Handoff, QuitReply,
};
use crate::{bridge::Bridge, config::Config, launch::Readiness};
use grapt_client::{
    client::ConnectionStatus,
    wire::{AgentRow, ModelRow, SessionWireId},
    Bounds, Client,
};
use std::sync::{
    atomic::Ordering,
    mpsc::{self, Receiver, SyncSender},
};
use tokio::time::Instant;

/// Why the protocol loop ended after its bridge opened.
#[derive(Debug, thiserror::Error)]
pub enum DriverError {
    #[error("{0}")]
    Handoff(#[from] super::publish::OccupiedHandoff),
    #[error("{0}")]
    Wake(#[from] idle::WakeError),
    #[error("{0}")]
    ReadWorker(#[source] std::io::Error),
}

impl Backend {
    pub fn start(config: Config, ui_wake: SyncSender<()>) -> Result<Self, std::io::Error> {
        let (commands, rx) = mpsc::channel();
        let updates = Handoff::default();
        let (wake, ready) = mpsc::sync_channel(1);
        let worker_wake = wake.clone();
        let handoff = updates.clone();
        let _worker = std::thread::Builder::new()
            .name("tui-r-protocol".into())
            .spawn(move || {
                if let Err(error) = run(config, rx, &handoff, ready, worker_wake, &ui_wake) {
                    handoff.fail(error);
                    let _ = ui_wake.try_send(());
                }
            })?;
        Ok(Self {
            commands,
            updates,
            wake,
        })
    }
}

/// The protocol loop's client bounds: a pump takes at most 32 frames.
pub(super) const BOUNDS: Bounds = Bounds {
    max_retained_slices: 50_000,
    max_slice_bytes: 65_536,
    max_message_pages: 2_000,
    max_pending_events: 32,
    ..Bounds::PRODUCTION
};

fn run(
    config: Config,
    commands: Receiver<(CommandId, Command)>,
    updates: &Handoff,
    ready: Receiver<()>,
    wake: SyncSender<()>,
    ui_wake: &SyncSender<()>,
) -> Result<(), Failure> {
    let bounds = BOUNDS;
    let peer = Bridge::open(config.clone(), bounds, wake.clone()).map_err(Failure::Unattached)?;
    serve(
        config,
        commands,
        updates,
        ready,
        wake,
        ui_wake,
        Client::new(peer, bounds),
    )
    .map_err(Failure::Ended)
}

pub(super) fn serve(
    config: Config,
    commands: Receiver<(CommandId, Command)>,
    updates: &Handoff,
    ready: Receiver<()>,
    wake: SyncSender<()>,
    ui_wake: &SyncSender<()>,
    mut client: Client<Bridge>,
) -> Result<(), DriverError> {
    client.enable_paged_history();
    client.set_catalog_profile(&config.root);
    client.set_launch_preset(config.preset);
    client.set_launch_effort(config.reasoning_effort.clone());
    let directory = config
        .directory
        .clone()
        .filter(|_| config.session.is_none())
        .map(setup::Directory::new);
    // The launch's Session or directory draft is attached on the command
    // lane, so a slow service never holds the loop or a quit.
    let (startup, status, startup_wanted) = if directory.is_some() {
        (
            crate::launch::Readiness::Unresolved,
            "Connected".to_owned(),
            None,
        )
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
            crate::launch::Readiness::Connecting,
            setup::loading_status(config.session.is_some()).to_owned(),
            Some(setup::plan(
                config.session.as_ref(),
                config.directory.as_deref(),
            )),
        )
    };
    let roster = setup::roster(&client);
    let form_poll = forms::Poll::new(Instant::now());
    let reads = reads::Reads::start(wake.clone()).map_err(DriverError::ReadWorker)?;
    let git_branch = git_branch::BranchResolver::new(wake.clone());
    let stateengine = super::stateengine::StateEngineBridge::new(wake.clone());
    let published = Instant::now() - crate::FRAME_INTERVAL;
    let _ = wake.try_send(());
    Driver {
        config,
        commands,
        updates,
        ready,
        wake,
        ui_wake,
        client,
        directory,
        startup_retry: None,
        startup_wanted,
        attaching: startup::Attaching::No,
        startup_answered: updates.minted(),
        startup,
        roster,
        status,
        reads,
        git_branch,
        stateengine,
        published,
        form_poll,
        ledger: Ledger::default(),
        previous: None,
        selection: None,
        row_sync: RowSync::default(),
        reconciliations: (0, 0),
        read_revision: 0,
        permissions: reads::PermissionPoll::default(),
        connection_status: ConnectionStatus::Live,
        submissions: first_prompt::Submissions::default(),
        followups: followups::Submissions::default(),
        imports: import::Import::default(),
        stops: interrupt::Stops::default(),
        shells: user_shell::Shells::default(),
        pages: pages::Pages::default(),
        models: None,
        usage: None,
        catalog_needs: CatalogNeeds::default(),
        model_result: None,
        publish: true,
        catalog: CatalogRefresh::default(),
        lane: command_lane::Lane::default(),
        family: family::Family::default(),
        backlog: false,
        batch_left: 0,
        closing: Vec::new(),
        close_started: None,
    }
    .run()
}

#[derive(Default)]
struct CatalogNeeds {
    models: bool,
    connections: bool,
}

struct Driver<'a> {
    config: Config,
    commands: Receiver<(CommandId, Command)>,
    updates: &'a Handoff,
    ready: Receiver<()>,
    wake: SyncSender<()>,
    ui_wake: &'a SyncSender<()>,
    client: Client<Bridge>,
    directory: Option<setup::Directory>,
    startup_retry: Option<Instant>,
    /// A startup attachment to start once the command lane is free.
    startup_wanted: Option<setup::Plan>,
    /// Whether a startup attachment runs on the command lane; another
    /// waits for it.
    attaching: startup::Attaching,
    /// Startup reads minted below this were asked before the latest
    /// attachment settled, which answered them.
    startup_answered: CommandId,
    startup: Readiness,
    roster: Option<Vec<AgentRow>>,
    form_poll: forms::Poll,
    ledger: Ledger,
    previous: Option<SessionWireId>,
    selection: Option<CommandId>,
    row_sync: RowSync,
    reconciliations: (usize, u64),
    status: String,
    read_revision: u64,
    permissions: reads::PermissionPoll,
    connection_status: ConnectionStatus,
    submissions: first_prompt::Submissions,
    followups: followups::Submissions,
    imports: import::Import,
    stops: interrupt::Stops,
    /// The `!command` waiting for its command to end, off the lane.
    shells: user_shell::Shells,
    pages: pages::Pages,
    models: Option<Vec<ModelRow>>,
    /// The last usage read, until a view carries it.
    usage: Option<Result<crate::usage::report::UsageHistory, crate::usage::report::UsageReadError>>,
    catalog_needs: CatalogNeeds,
    model_result: Option<(CommandId, bool)>,
    publish: bool,
    catalog: CatalogRefresh,
    reads: reads::Reads,
    git_branch: git_branch::BranchResolver,
    stateengine: super::stateengine::StateEngineBridge,
    lane: command_lane::Lane,
    family: family::Family,
    published: Instant,
    backlog: bool,
    /// Commands of the batch now running not yet handled.
    batch_left: usize,
    /// Quits that arrived while a prompt was being sent, answered once it
    /// settles, so the close sees what the prompt started.
    closing: Vec<QuitReply>,
    /// The Session a prompt was accepted in, or may have been, while those
    /// quits waited: the close stops it rather than trust a view not yet
    /// pumped or a selection that has since moved.
    close_started: Option<SessionWireId>,
}

impl Driver<'_> {
    fn run(mut self) -> Result<(), DriverError> {
        loop {
            self.publish |= self.followups.reconcile(&self.client);
            let workspace_dir = self.client.form_location().map(|l| l.directory);
            self.publish |= self.git_branch.observe(workspace_dir.as_deref());
            self.publish |= self.git_branch.poll();
            self.stateengine.observe(workspace_dir.as_deref());
            self.publish |= self.stateengine.poll();
            self.collect_results();
            self.publish_update()?;
            self.pause()?;
            // A wanted startup attachment takes the lane before any command,
            // so none runs ahead of it and is then replaced by it.
            self.start_wanted();
            self.read_commands();
            self.advance_startup();
            self.settle_lane();
            if self.startup.attached() {
                self.pump_session();
                // A frame that changed no view can still free a parked answer;
                // settle it in this pass rather than wait for another wake.
                if self.lane.parked() {
                    self.settle_lane();
                }
                self.settle_session_work();
                self.observe_connection();
                self.refresh_reads();
            } else {
                self.reconnect_unattached();
            }
        }
    }

    fn collect_results(&mut self) {
        self.ledger.collect(
            &mut self.submissions,
            &mut self.followups,
            &mut self.model_result,
        );
    }

    fn publish_update(&mut self) -> Result<(), DriverError> {
        // Token/child events still pass the common validator. A protocol wake
        // alone does not request a UI frame when its projection did not change.
        // A view is built only into a vacant slot, so none is ever dropped;
        // the UI's take wakes this loop to build the next one.
        if self.publish
            && self.published.elapsed() >= crate::FRAME_INTERVAL
            && self.updates.vacant()
        {
            let generation = (
                if self.client.browsing_history() {
                    0
                } else {
                    self.client.diagnostics().reconciliations
                },
                self.client.history_revision(),
            );
            let selected = self.client.selected().cloned();
            for done in self.ledger.completions() {
                if !done.keep_for(selected.as_ref()) {
                    self.models = None;
                    self.status = done.notice.clone();
                }
            }
            let reconcile = self.selection.is_none()
                && self.previous == selected
                && generation.1 == self.reconciliations.1
                && generation.0 != self.reconciliations.0;
            let reset = self.selection.is_some()
                || self.previous != selected
                || generation != self.reconciliations;
            let rows = self
                .client
                .display_view()
                .map(|v| v.slices.as_slice())
                .unwrap_or_default();
            let mut delta = self.row_sync.diff(rows, reset);
            diff_labels::relative(
                delta
                    .rows
                    .iter_mut()
                    .chain(delta.patches.iter_mut().map(|(_, row)| row)),
                self.client.project(),
                self.client.form_location().as_ref(),
            );
            self.previous = selected.clone();
            self.reconciliations = generation;
            self.start_family_read();
            let update = self.snapshot(selected, reconcile, delta);
            self.updates.put(update)?;
            let _ = self.ui_wake.try_send(());
            self.published = tokio::time::Instant::now();
            // A preview read's answer publishes again when it settles.
            self.publish = false;
        }
        Ok(())
    }

    /// Start the next family preview on the read worker; never waits on it.
    fn start_family_read(&mut self) {
        if let Some(prepared) = self.family.refresh(&self.client) {
            if let Err(error) = self.reads.preview(&mut self.client, prepared) {
                self.family.unsent(&error);
            }
        }
    }

    fn pause(&self) -> Result<(), idle::WakeError> {
        let paint = (self.publish && self.updates.vacant())
            .then(|| crate::FRAME_INTERVAL.saturating_sub(self.published.elapsed()));
        // Refreshes held behind a pending resume keep their due times but must
        // not wake the loop; the resume's own deadline and the socket still do.
        let held = self.client.resume_pending();
        idle::pause(
            (self.updates, self.ui_wake, &self.ready),
            self.backlog || self.lane.ready(),
            [
                if self.startup.attached() {
                    self.client.recovery_wait()
                } else {
                    self.client.reconnect_wait()
                },
                (self.startup.attached() && !held)
                    .then(|| self.catalog.wait(tokio::time::Instant::now()))
                    .flatten(),
                paint,
                self.permissions
                    .wait(tokio::time::Instant::now())
                    .filter(|_| !held),
                self.startup_retry
                    .map(|at| at.saturating_duration_since(tokio::time::Instant::now())),
                self.directory.as_ref().and_then(setup::Directory::wait),
                (self.startup.attached() && !self.client.catalog_pending() && !held)
                    .then(|| self.form_poll.wait(tokio::time::Instant::now()))
                    .flatten(),
            ],
        )
    }

    fn advance_startup(&mut self) {
        self.collect_results();
        if let Some(notice) = self.stops.advance() {
            self.status = notice;
            self.publish = true;
            let _ = self.ui_wake.try_send(());
            let _ = self.wake.try_send(());
        }
        if let Some(notice) = self.shells.advance() {
            self.status = notice;
            self.publish = true;
            let _ = self.ui_wake.try_send(());
        }
        match self
            .directory
            .as_mut()
            .and_then(|directory| directory.advance(&mut self.client))
        {
            Some(setup::Advance::Attach) => {
                self.want_startup(setup::plan(None, None));
            }
            Some(setup::Advance::Unresolved) => {
                self.startup = crate::launch::Readiness::Unresolved;
                self.status = "Connected; repository unresolved".to_owned();
                self.publish = true;
            }
            None => {}
        }
        if self.startup != crate::launch::Readiness::Paused {
            self.startup_retry = None;
        }
        // A launch with nobody at the terminal must not wait for Ctrl+O when
        // the service was only slow to answer a read.
        if self
            .startup_retry
            .is_some_and(|at| at <= tokio::time::Instant::now())
        {
            self.startup_retry = None;
            self.publish = true;
            self.retry_startup();
        }
        self.start_wanted();
    }

    fn settle_lane(&mut self) {
        // Commands settle in every startup state: a paused startup still
        // searches Sessions, and its retry waits behind what runs on the lane.
        self.lane.settle(&mut self.client, &mut self.reads);
        self.settle_submissions();
        self.deliver();
        self.publish |= self.lane.apply(closing::Holders {
            ledger: &mut self.ledger,
            selection: &mut self.selection,
            pages: &mut self.pages,
            roster: &mut self.roster,
            models: &mut self.models,
            usage: &mut self.usage,
            status: &mut self.status,
        });
        if self.lane.left_unselected() {
            self.startup = crate::launch::Readiness::Manual;
        }
        if !self.lane.submitting() {
            let started = std::mem::take(&mut self.close_started);
            for reply in std::mem::take(&mut self.closing) {
                self.close(reply, started.clone());
            }
        }
    }

    fn pump_session(&mut self) {
        match if self.client.catalog_pending() {
            Ok(false)
        } else {
            self.reads.begin_forms(
                &mut self.client,
                &mut self.form_poll,
                tokio::time::Instant::now(),
            )
        } {
            Ok(changed) => self.publish |= changed,
            Err(error) => {
                self.publish = true;
                if !self.client.peer_mut().read_health.transient(&error) {
                    self.status = format!("Questions unavailable; last drafts kept: {error}");
                }
            }
        }
        let decoded_before = self.client.diagnostics().frames_decoded;
        let taken_before = self.client.peer_mut().frames_taken();
        let pumped = self.client.pump();
        // A pump that used its whole budget leaves the rest queued, and their
        // wakes were already spent: go round again rather than sleep on them.
        let bridge = self.client.peer_mut();
        let budget = u64::try_from(BOUNDS.max_pending_events).unwrap_or(u64::MAX);
        if bridge.frames_taken().wrapping_sub(taken_before) >= budget && bridge.frames_waiting() {
            let _ = self.wake.try_send(());
        }
        crate::transcript::profile::decoded(
            self.client
                .diagnostics()
                .frames_decoded
                .saturating_sub(decoded_before),
        );
        if self.client.take_providers_changed() {
            // Newly published providers: revalidate the catalog the next
            // model picker reads, without opening or closing any picker.
            let refreshed = self.refresh_models();
            if refreshed.is_err() {
                self.record_command_result(refreshed);
            }
        }
        match pumped {
            Ok(true) => {
                self.publish = true;
                let _ = self.wake.try_send(());
            }
            Ok(false) => {}
            Err(e) => {
                self.publish = true;
                if !self.client.peer_mut().read_health.transient(&e) {
                    self.status = e.to_string();
                }
            }
        }
    }

    fn settle_session_work(&mut self) {
        // Periodic reads answered on their own connection apply here, between
        // pumps; the loop never waits for one.
        let polls = (
            &mut self.permissions,
            &mut self.catalog,
            &mut self.form_poll,
        );
        let (settled, notice) = self.reads.settle(
            &mut self.client,
            polls,
            tokio::time::Instant::now(),
            &self.wake,
        );
        self.publish |= settled;
        if let Some(notice) = notice {
            self.status = notice;
        }
        if let Some((prepared, answer)) = self.reads.previewed(&mut self.client) {
            self.publish |= self.family.settle(&self.client, prepared, answer);
        }
        if !self.client.catalog_pending() {
            if self.catalog_needs.models {
                self.models = Some(self.client.models().to_vec());
                self.catalog_needs.models = false;
                self.publish = true;
            }
            if self.catalog_needs.connections {
                self.roster = setup::roster(&self.client);
                self.catalog_needs.connections = false;
                self.publish = true;
            }
        }
        // A prompt in flight holds operator work that can move the selection,
        // such as a worktree open, until it settles.
        if !self.lane.submitting()
            && (!self.submissions.preparing() || !self.stops.pending_for(self.client.selected()))
        {
            if let Some(notice) = self.submissions.advance(&mut self.client) {
                self.status = notice;
                self.publish = true;
            }
            self.deliver();
        }
        if let Some(notice) = self.imports.advance(&mut self.submissions) {
            self.status = notice;
            self.publish = true;
        }
        if self.imports.busy() && self.submissions.command.is_some() {
            let _ = self.wake.try_send(());
        }
    }

    fn observe_connection(&mut self) {
        let resolved = (self.startup == crate::launch::Readiness::Loading)
            .then(|| crate::launch::readiness(&self.client))
            .filter(|readiness| *readiness != crate::launch::Readiness::Loading);
        if let Some(readiness) = resolved {
            self.startup = readiness;
            self.roster = setup::roster(&self.client);
            if self.status == setup::loading_status(self.config.session.is_some()) {
                self.status = if self.startup == crate::launch::Readiness::Ready {
                    "Connected".to_owned()
                } else {
                    self.client
                        .catalog_status()
                        .unwrap_or(if self.config.session.is_none() {
                            "Connected; choose agent and model"
                        } else {
                            "Saved choices unavailable; choose agent/model; draft kept"
                        })
                        .to_owned()
                };
            }
            self.publish = true;
        }
        let next_connection = self.client.connection_status();
        let replacing = self.client.stream_replacing();
        if next_connection != self.connection_status {
            self.connection_status = next_connection;
            self.publish = true;
            match self.connection_status {
                grapt_client::client::ConnectionStatus::Live => {
                    // Only clear the reconnect notice we raised; never erase a
                    // real refusal or error banner when the stream returns.
                    if self.status == "Service reconnecting; draft kept" {
                        self.status = if self.startup == crate::launch::Readiness::Loading {
                            setup::loading_status(self.config.session.is_some()).into()
                        } else if self.submissions.preparing() {
                            first_prompt::SUBMITTING.into()
                        } else {
                            "Connected".into()
                        };
                    }
                }
                _ if !replacing => {
                    self.status = "Service reconnecting; draft kept".into();
                }
                _ => {}
            }
        } else if next_connection != grapt_client::client::ConnectionStatus::Live
            && !replacing
            && (self.status == "Connected" || self.status == first_prompt::SUBMITTING)
        {
            // A session-switch swap failed after suppressing the initial flip:
            // surface the reconnect notice now without overwriting real errors.
            self.status = "Service reconnecting; draft kept".into();
            self.publish = true;
        }
    }

    fn refresh_reads(&mut self) {
        // A pending resume starts no read: the refresh stays queued until
        // the first frame answers it.
        match self.permissions.refresh(
            &mut self.client,
            &mut self.reads,
            tokio::time::Instant::now(),
        ) {
            Ok(started) => self.publish |= started,
            Err(e) => {
                self.publish = true;
                self.status = e.to_string();
            }
        }
        match self.catalog.refresh(
            &mut self.client,
            &mut self.reads,
            tokio::time::Instant::now(),
        ) {
            Ok(true) => self.publish = true,
            Ok(false) => {}
            Err(e) => {
                self.publish = true;
                if !self.client.peer_mut().read_health.transient(&e) {
                    self.status = e.to_string();
                }
            }
        }
        let revision = self.client.peer_mut().read_health.revision();
        if revision != self.read_revision {
            self.read_revision = revision;
            self.publish = true;
        }
    }
}
