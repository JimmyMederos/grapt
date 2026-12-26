//! Background periodic reads, workspace watchers, and on-demand catalog payloads.
use crate::backend::{
    family, forms, git_branch,
    reads::{self, CatalogRefresh},
    setup, stateengine, CommandId, Preview,
};
use crate::bridge::Bridge;
use crate::usage_report::{UsageHistory, UsageReadError};
use grapt_client::{
    wire::{AgentRow, ModelRow},
    Client,
};
use std::sync::mpsc::SyncSender;
use std::time::Duration;
use tokio::time::Instant;

/// Background periodic reads (permissions, catalog, forms, family previews) and read-worker handle.
pub(super) struct Polls {
    pub(super) reads: reads::Reads,
    permissions: reads::PermissionPoll,
    catalog: CatalogRefresh,
    form_poll: forms::Poll,
    family: family::Family,
    read_revision: u64,
}

impl Polls {
    pub(super) fn new(wake: SyncSender<()>, now: Instant) -> Result<Self, std::io::Error> {
        let form_poll = forms::Poll::new(now);
        let reads = reads::Reads::start(wake)?;
        Ok(Self {
            reads,
            permissions: reads::PermissionPoll::default(),
            catalog: CatalogRefresh::default(),
            form_poll,
            family: family::Family::default(),
            read_revision: 0,
        })
    }

    pub(super) fn family(&self) -> &family::Family {
        &self.family
    }

    pub(super) fn take_previews(&mut self) -> Vec<Preview> {
        self.family.take_previews()
    }

    /// Start the next family preview on the read worker; never waits on it.
    pub(super) fn start_family_read(&mut self, client: &mut Client<Bridge>) {
        if let Some(prepared) = self.family.refresh(client) {
            if let Err(error) = self.reads.preview(client, prepared) {
                self.family.unsent(&error);
            }
        }
    }

    pub(super) fn begin_forms(
        &mut self,
        client: &mut Client<Bridge>,
        now: Instant,
    ) -> (bool, Option<String>) {
        let started = if client.catalog_pending() {
            Ok(false)
        } else {
            self.reads.begin_forms(client, &mut self.form_poll, now)
        };
        match started {
            Ok(changed) => (changed, None),
            Err(error) => {
                let notice = (!client.peer_mut().read_health.transient(&error))
                    .then(|| format!("Questions unavailable; last drafts kept: {error}"));
                (true, notice)
            }
        }
    }

    /// Settle periodic read answers and any completed family preview.
    pub(super) fn settle(
        &mut self,
        client: &mut Client<Bridge>,
        now: Instant,
        wake: &SyncSender<()>,
    ) -> (bool, Option<String>) {
        let polls = (
            &mut self.permissions,
            &mut self.catalog,
            &mut self.form_poll,
        );
        let (mut dirty, notice) = self.reads.settle(client, polls, now, wake);
        if let Some((prepared, answer)) = self.reads.previewed(client) {
            dirty |= self.family.settle(client, prepared, answer);
        }
        (dirty, notice)
    }

    /// Refresh periodic permission and catalog polls and observe read-health revisions.
    pub(super) fn refresh(
        &mut self,
        client: &mut Client<Bridge>,
        now: Instant,
    ) -> (bool, Option<String>) {
        let mut dirty = false;
        let mut notice = None;
        match self.permissions.refresh(client, &mut self.reads, now) {
            Ok(started) => dirty |= started,
            Err(error) => {
                dirty = true;
                notice = Some(error.to_string());
            }
        }
        match self.catalog.refresh(client, &mut self.reads, now) {
            Ok(true) => dirty = true,
            Ok(false) => {}
            Err(error) => {
                dirty = true;
                if !client.peer_mut().read_health.transient(&error) {
                    notice = Some(error.to_string());
                }
            }
        }
        let revision = client.peer_mut().read_health.revision();
        if revision != self.read_revision {
            self.read_revision = revision;
            dirty = true;
        }
        (dirty, notice)
    }

    /// Sleep deadlines for catalog, permission, and form polls.
    pub(super) fn waits(
        &self,
        client: &Client<Bridge>,
        attached: bool,
        held: bool,
        now: Instant,
    ) -> [Option<Duration>; 3] {
        use grapt_client::PeriodicRead;
        [
            (attached && !held && !self.reads.busy(PeriodicRead::Sessions))
                .then(|| self.catalog.wait(now))
                .flatten(),
            (attached && !held && !self.reads.busy(PeriodicRead::Permissions))
                .then(|| self.permissions.wait(now))
                .flatten(),
            (attached && !client.catalog_pending() && !held)
                .then(|| self.form_poll.wait(now))
                .flatten(),
        ]
    }
}

/// Local workspace observers (git branch and stateengine bridge).
pub(super) struct WorkspaceWatch {
    git_branch: git_branch::BranchResolver,
    stateengine: stateengine::StateEngineBridge,
}

impl WorkspaceWatch {
    pub(super) fn new(wake: SyncSender<()>, runtime: Option<tokio::runtime::Handle>) -> Self {
        Self {
            git_branch: git_branch::BranchResolver::new(wake.clone()),
            stateengine: stateengine::StateEngineBridge::new(wake, runtime),
        }
    }

    pub(super) fn observe_and_poll(&mut self, workspace_dir: Option<&str>) -> bool {
        let mut changed = self.git_branch.observe(workspace_dir);
        changed |= self.git_branch.poll();
        self.stateengine.observe(workspace_dir);
        changed |= self.stateengine.poll();
        changed
    }

    pub(super) fn request_stateengine(&mut self, request: stateengine::StateEngineRequest) {
        self.stateengine.request(request);
    }

    pub(super) fn branch(&self) -> Option<String> {
        self.git_branch.current()
    }

    pub(super) fn stateengine_snapshot(&self) -> stateengine::StateEngineSnapshot {
        self.stateengine.current()
    }
}

#[derive(Default)]
struct CatalogNeeds {
    models: bool,
    connections: bool,
}

/// On-demand picker and report payloads waiting to be carried by the next view.
pub(super) struct CatalogPayloads {
    pub(super) roster: Option<Vec<AgentRow>>,
    pub(super) models: Option<Vec<ModelRow>>,
    /// The last usage read, until a view carries it.
    pub(super) usage: Option<Result<UsageHistory, UsageReadError>>,
    needs: CatalogNeeds,
    pub(super) model_result: Option<(CommandId, bool)>,
}

impl CatalogPayloads {
    pub(super) fn new(client: &Client<Bridge>) -> Self {
        Self {
            roster: setup::roster(client),
            models: None,
            usage: None,
            needs: CatalogNeeds::default(),
            model_result: None,
        }
    }

    pub(super) fn fulfill(&mut self, client: &Client<Bridge>) -> bool {
        if client.catalog_pending() {
            return false;
        }
        let mut changed = false;
        if self.needs.models {
            self.models = Some(client.models().to_vec());
            self.needs.models = false;
            changed = true;
        }
        if self.needs.connections {
            self.roster = setup::roster(client);
            self.needs.connections = false;
            changed = true;
        }
        changed
    }

    pub(super) fn request_models(&mut self) {
        self.needs.models = true;
    }

    pub(super) fn request_connections(&mut self) {
        self.needs.connections = true;
    }

    pub(super) fn refresh_roster(&mut self, client: &Client<Bridge>) {
        self.roster = setup::roster(client);
    }

    pub(super) fn open_roster(&mut self, client: &Client<Bridge>) {
        self.roster = Some(client.agents().to_vec());
    }

    pub(super) fn clear_roster(&mut self) {
        self.roster = None;
    }

    pub(super) fn clear_models(&mut self) {
        self.models = None;
    }

    pub(super) fn set_models(&mut self, models: Option<Vec<ModelRow>>) {
        if models.is_some() {
            self.models = models;
        }
    }

    pub(super) fn refuse_model(&mut self, id: CommandId) {
        self.model_result = Some((id, false));
    }

    pub(super) fn take_models(&mut self) -> Option<Vec<ModelRow>> {
        self.models.take()
    }

    pub(super) fn take_roster(&mut self) -> Option<Vec<AgentRow>> {
        self.roster.take()
    }

    pub(super) fn take_usage(&mut self) -> Option<Result<UsageHistory, UsageReadError>> {
        self.usage.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::Bridge;
    use grapt_client::{Bounds, Client};
    use std::sync::mpsc;

    #[test]
    fn unattached_polls_never_emit_zero_delay_spin_deadlines(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (wake, _ready) = mpsc::sync_channel(1);
        let now = Instant::now();
        let mut polls = Polls::new(wake.clone(), now)?;
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let rpc = grapt_client::http::HttpConnection::attach(
            listener.local_addr()?,
            grapt_client::http::BasicCredential::new("fixture", "local-only")?,
            Bounds::PRODUCTION,
        );
        let bridge = Bridge::test_rpc(rpc);
        let mut client = Client::new(bridge, Bounds::PRODUCTION);

        // Arm both permission and catalog retries in the past (simulating a
        // transient 503 right before Launch transitions into Readiness::Paused).
        polls.permissions.arm_retry_for_test(now);
        polls.catalog.arm_retry_for_test(now);
        let later = now + Duration::from_secs(2);

        assert_eq!(
            polls.waits(&client, false, false, later),
            [None, None, None],
            "unattached loop must never return Some(Duration::ZERO) from polls"
        );
        assert_eq!(
            polls.waits(&client, true, true, later),
            [None, None, None],
            "held resume must never return poll deadlines"
        );
        assert_eq!(
            polls.waits(&client, true, false, later)[..2],
            [Some(Duration::ZERO), Some(Duration::ZERO)],
            "attached unheld polls still wake promptly when due"
        );

        // A past-due catalog retry whose sessions_dirty flag already cleared
        // must disarm on refresh instead of spinning forever at Duration::ZERO.
        client
            .peer_mut()
            .sessions_dirty
            .store(false, std::sync::atomic::Ordering::Release);
        assert!(!polls
            .catalog
            .refresh(&mut client, &mut polls.reads, later)?);
        assert_eq!(
            polls.catalog.wait(later),
            None,
            "consumed due catalog retry with clean flag must clear its deadline"
        );
        Ok(())
    }
}
