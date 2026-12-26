//! Drives the client connection, command lane and bounded update handoff.
mod commands;
mod polls;
mod projection;
mod startup;
mod work;
use super::{
    closing, failure::DriverError, first_prompt, idle, ledger::Ledger, pages, setup, Backend,
    Command, CommandId, Failure, Handoff,
};
use crate::{bridge::Bridge, config::Config};
use grapt_client::{client::ConnectionStatus, Bounds, Client};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

/// Last chance for a panic close to reach the service before routes are cancelled.
const STOP_GRACE: Duration = Duration::from_millis(500);

/// Own the protocol worker separately from the command and update channels.
/// The worker has its own wake sender, so merely dropping the UI cannot
/// disconnect its wait.
pub(crate) struct Running {
    backend: Backend,
    service: Option<Arc<dyn crate::service::Service>>,
    startup: Arc<Mutex<Option<Config>>>,
    finished: Receiver<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl std::ops::Deref for Running {
    type Target = Backend;

    fn deref(&self) -> &Backend {
        &self.backend
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.updates.stop();
        let _ = self.wake.try_send(());
        // Claiming startup and revoking it are mutually exclusive. A blocked
        // attachment, including one provided by a third party, cannot acquire
        // the runtime or start a driver once we take the configuration back.
        let attaching = self
            .startup
            .lock()
            .is_ok_and(|mut start| start.take().is_some());
        if let Some(service) = &self.service {
            if !attaching {
                // Give an active driver time to deliver its final stops.
                let _ = self.finished.recv_timeout(STOP_GRACE);
            }
            service.cancel_interface();
        }
        // Always join local services and active drivers. A silent HTTP peer
        // or a third-party service may never release its initial attachment.
        if attaching
            && !self
                .service
                .as_ref()
                .is_some_and(|s| s.cancellable_attachment())
        {
            return;
        }
        if let Some(worker) = self.thread.take() {
            let _ = worker.join();
        }
    }
}

impl Backend {
    pub fn start(config: Config, ui_wake: SyncSender<()>) -> Result<Running, std::io::Error> {
        let (commands, rx) = mpsc::channel();
        let updates = Handoff::default();
        let (wake, ready) = mpsc::sync_channel(1);
        let worker_wake = wake.clone();
        let handoff = updates.clone();
        let service = config.service.clone();
        let attachment = Config {
            runtime: None,
            ..config.clone()
        };
        let startup = Arc::new(Mutex::new(Some(config)));
        let pending = Arc::downgrade(&startup);
        let (done, finished) = mpsc::sync_channel(1);
        let worker = std::thread::Builder::new()
            .name("tui-r-protocol".into())
            .spawn(move || {
                let _done = done;
                if let Err(error) = run(
                    attachment,
                    pending,
                    rx,
                    &handoff,
                    ready,
                    worker_wake,
                    &ui_wake,
                ) {
                    handoff.fail(error);
                    let _ = ui_wake.try_send(());
                }
            })?;
        Ok(Running {
            backend: Self {
                commands,
                updates,
                wake,
            },
            service,
            startup,
            finished,
            thread: Some(worker),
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
    attachment: Config,
    startup: std::sync::Weak<Mutex<Option<Config>>>,
    commands: Receiver<(CommandId, Command)>,
    updates: &Handoff,
    ready: Receiver<()>,
    wake: SyncSender<()>,
    ui_wake: &SyncSender<()>,
) -> Result<(), Failure> {
    let bounds = BOUNDS;
    let attached = attachment.attach(bounds);
    if updates.stopped() {
        return Ok(());
    }
    let peer = Bridge::from_attachment(attachment, bounds, wake.clone(), attached)
        .map_err(Failure::Unattached)?;
    let Some(config) = startup
        .upgrade()
        .and_then(|start| start.lock().ok()?.take())
    else {
        return Ok(());
    };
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
    let now = Instant::now();
    let (launch, status) = startup::Launch::new(&config, &mut client, updates.minted());
    let catalog = polls::CatalogPayloads::new(&client);
    let polls = polls::Polls::new(wake.clone(), now).map_err(DriverError::ReadWorker)?;
    let workspace = polls::WorkspaceWatch::new(wake.clone(), config.runtime.clone());
    let projection = projection::Projection::new(now);
    let _ = wake.try_send(());
    Driver {
        config,
        commands,
        updates,
        ready,
        wake,
        ui_wake,
        client,
        launch,
        projection,
        polls,
        workspace,
        catalog,
        work: work::SessionWork::default(),
        dispatch: work::CommandDispatch::default(),
        ledger: Ledger::default(),
        pages: pages::Pages::default(),
        status,
        connection_status: ConnectionStatus::Live,
    }
    .run()
}

struct Driver<'a> {
    config: Config,
    commands: Receiver<(CommandId, Command)>,
    updates: &'a Handoff,
    ready: Receiver<()>,
    wake: SyncSender<()>,
    ui_wake: &'a SyncSender<()>,
    client: Client<Bridge>,
    launch: startup::Launch,
    projection: projection::Projection,
    polls: polls::Polls,
    workspace: polls::WorkspaceWatch,
    catalog: polls::CatalogPayloads,
    work: work::SessionWork,
    dispatch: work::CommandDispatch,
    ledger: Ledger,
    pages: pages::Pages,
    status: String,
    connection_status: ConnectionStatus,
}

impl Driver<'_> {
    fn run(mut self) -> Result<(), DriverError> {
        while !self.updates.stopped() {
            let followups_changed = self.work.reconcile_followups(&self.client);
            self.projection.mark_if(followups_changed);
            let workspace_dir = self.client.form_location().map(|l| l.directory);
            let workspace_changed = self.workspace.observe_and_poll(workspace_dir.as_deref());
            self.projection.mark_if(workspace_changed);
            self.collect_results();
            self.publish_update()?;
            self.pause()?;
            if self.updates.stopped() {
                break;
            }
            // A wanted startup attachment takes the lane before any command,
            // so none runs ahead of it and is then replaced by it.
            self.start_wanted();
            self.read_commands();
            self.advance_startup();
            self.settle_lane();
            if self.launch.attached() {
                self.pump_session();
                // A frame that changed no view can still free a parked answer;
                // settle it in this pass rather than wait for another wake.
                if self.dispatch.lane.parked() {
                    self.settle_lane();
                }
                self.settle_session_work();
                self.observe_connection();
                self.refresh_reads();
            } else {
                self.reconnect_unattached();
            }
        }
        self.drain_stops();
        Ok(())
    }

    /// PanicClose queues its quit just before the UI drops us. Process only
    /// stop requests, never a queued submit, and keep the stop peer alive
    /// long enough to deliver it even if no one waits for the acknowledgement.
    fn drain_stops(&mut self) {
        for command in self.dispatch.lane.take_stops(&self.commands, self.updates) {
            match command {
                Command::Quit(reply) => self.close(reply, None),
                stop => {
                    self.work
                        .stops
                        .dispatch(&mut self.client, stop, None, &self.wake);
                }
            }
        }
        let deadline = Instant::now() + STOP_GRACE;
        loop {
            if self.dispatch.is_closing() {
                self.settle_lane();
                // A just-arrived submit answer may be parked behind frames
                // whose wake we already consumed. Apply them before waiting.
                if self.dispatch.lane.parked() {
                    let _ = self.client.pump();
                    self.settle_lane();
                }
            }
            let _ = self.work.stops.advance();
            if !self.dispatch.is_closing() && !self.work.stops.busy() {
                break;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || self.ready.recv_timeout(left).is_err() {
                break;
            }
        }
    }

    fn collect_results(&mut self) {
        self.work
            .collect_into(&mut self.ledger, &mut self.catalog.model_result);
    }

    fn publish_update(&mut self) -> Result<(), DriverError> {
        // Token/child events still pass the common validator. A protocol wake
        // alone does not request a UI frame when its projection did not change.
        // A view is built only into a vacant slot, so none is ever dropped;
        // the UI's take wakes this loop to build the next one.
        if self.projection.due(self.updates.vacant()) {
            let (selected, reconcile, delta) = self.projection.prepare_frame(&self.client);
            for done in self.ledger.completions() {
                if !done.keep_for(selected.as_ref()) {
                    self.catalog.clear_models();
                    self.status = done.notice.clone();
                }
            }
            self.polls.start_family_read(&mut self.client);
            let update = self.snapshot(selected, reconcile, delta);
            self.updates.put(update)?;
            let _ = self.ui_wake.try_send(());
            // A preview read's answer publishes again when it settles.
            self.projection.mark_published(Instant::now());
        }
        Ok(())
    }

    fn pause(&self) -> Result<(), super::failure::WakeError> {
        let now = Instant::now();
        let paint = self.projection.paint_wait(self.updates.vacant());
        // Refreshes held behind a pending resume keep their due times but must
        // not wake the loop; the resume's own deadline and the socket still do.
        let held = self.client.resume_pending();
        let attached = self.launch.attached();
        let [catalog_wait, permission_wait, form_wait] =
            self.polls.waits(&self.client, attached, held, now);
        idle::pause(
            (self.updates, self.ui_wake, &self.ready),
            self.dispatch.has_ready_work(),
            [
                if attached {
                    self.client.recovery_wait()
                } else {
                    self.client.reconnect_wait()
                },
                catalog_wait,
                paint,
                permission_wait,
                self.launch.wait_retry(now),
                self.launch.wait_directory(),
                form_wait,
            ],
        )
    }

    fn advance_startup(&mut self) {
        self.collect_results();
        if let Some(notice) = self.work.advance_async(&self.wake, self.ui_wake) {
            self.status = notice;
            self.projection.mark_dirty();
        }
        match self.launch.advance_directory(&mut self.client) {
            Some(setup::Advance::Attach) => {
                self.want_startup(setup::plan(None, None));
            }
            Some(setup::Advance::Unresolved) => {
                self.launch.enter_unresolved();
                self.status = "Connected; repository unresolved".to_owned();
                self.projection.mark_dirty();
            }
            None => {}
        }
        // A launch with nobody at the terminal must not wait for Ctrl+O when
        // the service was only slow to answer a read.
        if self.launch.take_due_retry(Instant::now()) {
            self.projection.mark_dirty();
            self.retry_startup();
        }
        self.start_wanted();
    }

    fn settle_lane(&mut self) {
        // Commands settle in every startup state: a paused startup still
        // searches Sessions, and its retry waits behind what runs on the lane.
        self.dispatch
            .lane
            .settle(&mut self.client, &mut self.polls.reads);
        self.settle_submissions();
        self.deliver();
        let applied = self.dispatch.lane.apply(closing::Holders {
            ledger: &mut self.ledger,
            selection: &mut self.projection.selection,
            pages: &mut self.pages,
            roster: &mut self.catalog.roster,
            models: &mut self.catalog.models,
            usage: &mut self.catalog.usage,
            status: &mut self.status,
        });
        self.projection.mark_if(applied);
        if self.dispatch.lane.left_unselected() {
            self.launch.enter_manual();
        }
        if let Some((started, replies)) = self.dispatch.take_ready_closes() {
            for reply in replies {
                self.close(reply, started.clone());
            }
        }
    }

    fn pump_session(&mut self) {
        let (forms_dirty, forms_notice) = self.polls.begin_forms(&mut self.client, Instant::now());
        self.projection.mark_if(forms_dirty);
        if let Some(notice) = forms_notice {
            self.status = notice;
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
            } else if self.status == "Connected; choose agent and model" {
                self.status = "Connected".into();
            }
        }
        match pumped {
            Ok(true) => {
                self.projection.mark_dirty();
                let _ = self.wake.try_send(());
            }
            Ok(false) => {}
            Err(error) => {
                self.projection.mark_dirty();
                if !self.client.peer_mut().read_health.transient(&error) {
                    self.status = error.to_string();
                }
            }
        }
    }

    fn settle_session_work(&mut self) {
        // Periodic reads answered on their own connection apply here, between
        // pumps; the loop never waits for one.
        let (settled, notice) = self
            .polls
            .settle(&mut self.client, Instant::now(), &self.wake);
        self.projection.mark_if(settled);
        if let Some(notice) = notice {
            self.status = notice;
        }
        let catalog_ready = self.catalog.fulfill(&self.client);
        self.projection.mark_if(catalog_ready);
        // A prompt in flight holds operator work that can move the selection,
        // such as a worktree open, until it settles.
        if self
            .work
            .can_advance_submission(self.dispatch.lane.submitting(), self.client.selected())
        {
            if let Some(notice) = self.work.submissions.advance(&mut self.client) {
                self.status = notice;
                self.projection.mark_dirty();
            }
            self.deliver();
        }
        if let Some(notice) = self.work.advance_imports(&self.wake) {
            self.status = notice;
            self.projection.mark_dirty();
        }
    }

    fn observe_connection(&mut self) {
        if self
            .launch
            .resolve_loading(&self.client, &self.config, &mut self.status)
        {
            self.catalog.refresh_roster(&self.client);
            self.projection.mark_dirty();
        }
        let next_connection = self.client.connection_status();
        let replacing = self.client.stream_replacing();
        if next_connection != self.connection_status {
            self.connection_status = next_connection;
            self.projection.mark_dirty();
            match self.connection_status {
                ConnectionStatus::Live => {
                    // Only clear the reconnect notice we raised; never erase a
                    // real refusal or error banner when the stream returns.
                    if self.status == "Service reconnecting; draft kept" {
                        self.status =
                            if self.launch.readiness() == crate::launch::Readiness::Loading {
                                setup::loading_status(self.config.session.is_some()).into()
                            } else if self.work.submissions.preparing() {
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
        } else if next_connection != ConnectionStatus::Live
            && !replacing
            && (self.status == "Connected" || self.status == first_prompt::SUBMITTING)
        {
            // A session-switch swap failed after suppressing the initial flip:
            // surface the reconnect notice now without overwriting real errors.
            self.status = "Service reconnecting; draft kept".into();
            self.projection.mark_dirty();
        }
    }

    fn refresh_reads(&mut self) {
        // A pending resume starts no read: the refresh stays queued until
        // the first frame answers it.
        let (dirty, notice) = self.polls.refresh(&mut self.client, Instant::now());
        self.projection.mark_if(dirty);
        if let Some(notice) = notice {
            self.status = notice;
        }
    }
}
