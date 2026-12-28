//! The production backing every execution, recovery and reconcile pass runs
//! on: the service store's clock and id mint presented as runtime
//! authorities, and the shared durable artifact store.

use std::path::Path;
use std::sync::Arc;

use grapt_runtime::{Clock, EventIds};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::{OsRandomIds, SystemClock};
use grapt_types::{ClockAuthority, EventId, IdAuthority};

use crate::execution_types::ExecutionRefusal;

/// Artifact key of the live production execution backend.
pub(crate) const PRODUCTION_ARTIFACT_KEY: &[u8] = b"secode-live-headless1-artifacts-v1";

#[derive(Debug)]
pub(crate) struct RuntimeClock(pub(crate) Arc<SystemClock>);

impl Clock for RuntimeClock {
    fn now_ms(&self) -> i64 {
        self.0.now().as_millis()
    }
}

#[derive(Debug)]
pub(crate) struct RuntimeEventIds(pub(crate) Arc<OsRandomIds>);

impl EventIds for RuntimeEventIds {
    fn mint(&self) -> EventId {
        match format!("evt_{}", self.0.mint().as_str()).parse() {
            Ok(event) => event,
            Err(_) => unreachable!("the event prefix plus a minted token is a valid EventId"),
        }
    }
}

/// The durable artifact store an execution writes, refused as composition.
pub(crate) fn open_artifacts(
    service_root: &Path,
) -> Result<FilesystemArtifactStore, ExecutionRefusal> {
    open_checkpoint_artifacts(service_root).map_err(ExecutionRefusal::compose_source)
}

/// Accounting can run before the first artifact has been written.
pub(crate) fn accounting_artifacts(service_root: &Path) -> Option<FilesystemArtifactStore> {
    FilesystemArtifactStore::open_existing(
        service_root.join("dogfood-artifacts"),
        PRODUCTION_ARTIFACT_KEY.to_vec(),
        Box::new(SystemClock),
    )
}

/// The same durable artifact store, opened for checkpoint reads.
pub(crate) fn open_checkpoint_artifacts(
    service_root: &Path,
) -> std::io::Result<FilesystemArtifactStore> {
    FilesystemArtifactStore::open(
        service_root.join("dogfood-artifacts"),
        PRODUCTION_ARTIFACT_KEY.to_vec(),
        Box::new(SystemClock),
    )
}
