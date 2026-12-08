//! Opening the shared durable artifact store for execution and checkpoints.
use super::ExecutionRefusal;
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::SystemClock;
use std::path::Path;

pub(in crate::dogfood) fn open_artifacts(
    service_root: &Path,
) -> Result<FilesystemArtifactStore, ExecutionRefusal> {
    open_checkpoint_artifacts(service_root).map_err(ExecutionRefusal::compose_source)
}

pub(in crate::dogfood) fn open_checkpoint_artifacts(
    service_root: &Path,
) -> std::io::Result<FilesystemArtifactStore> {
    FilesystemArtifactStore::open(
        service_root.join("dogfood-artifacts"),
        crate::dogfood::PRODUCTION_ARTIFACT_KEY.to_vec(),
        Box::new(SystemClock),
    )
}
