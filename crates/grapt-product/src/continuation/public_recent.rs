//! The product side of the public recent value: the engine projection
//! bound to this history owner's decoded tool rows, and the projected units
//! lifted into the wire text the compaction publishes.

use grapt_api::wire::Utf16Text;
use grapt_engine::continuation::recent::{
    self, RecentPreparationError, RecentProjectionError, WindowError, WindowToolRows,
};
use grapt_engine::continuation::rows::{BoundedWindow, StoredCall, StoredOutput};
use grapt_session::inbox::{ExposedStore, Inbox};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::write::EventStore;
use grapt_types::{SessionId, ToolCallId};

use super::history_tool::{stored_calls_for, stored_outputs_for};

/// The recent projection's tool rows, decoded by the tool-history owner
/// with its reused-call, permission and image identities.
#[derive(Debug)]
pub(crate) struct DurableToolRows;

impl grapt_engine::continuation::retained_facts::ToolCallLookup for DurableToolRows {
    fn call_in_window(
        &self,
        store: &EventStore,
        session: &SessionId,
        artifacts: &FilesystemArtifactStore,
        window: BoundedWindow,
        call: &ToolCallId,
    ) -> Result<Option<StoredCall>, WindowError> {
        Ok(
            stored_calls_for(store, session, artifacts, window, Some(call), None)?
                .into_iter()
                .next(),
        )
    }
}

impl WindowToolRows for DurableToolRows {
    fn calls(
        &self,
        store: &EventStore,
        session: &SessionId,
        artifacts: &FilesystemArtifactStore,
        window: BoundedWindow,
        budget: &mut usize,
    ) -> Result<Vec<StoredCall>, WindowError> {
        stored_calls_for(store, session, artifacts, window, None, Some(budget))
    }

    fn outputs(
        &self,
        store: &EventStore,
        session: &SessionId,
        artifacts: &FilesystemArtifactStore,
        window: BoundedWindow,
        budget: (&mut usize, &[StoredCall]),
    ) -> Result<Vec<StoredOutput>, WindowError> {
        stored_outputs_for(store, session, artifacts, window, None, Some(budget))
    }
}

/// The public recent value the in-progress compaction publishes through
/// `head`. The caller holds the inbox guard.
pub(super) fn prepare<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    head: u64,
) -> Result<Utf16Text, RecentPreparationError> {
    let units = recent::prepare_recent(inbox, artifacts, &DurableToolRows, session, head)?;
    Ok(wire_text(units)?)
}

/// Projected units as the wire text. The projection clips to the DTO
/// string bound by the same measure, so a refusal here is a broken bound,
/// reported rather than truncated.
pub(crate) fn wire_text(units: Vec<u16>) -> Result<Utf16Text, RecentProjectionError> {
    Utf16Text::try_new(units).map_err(RecentProjectionError::InvalidPublishedText)
}
