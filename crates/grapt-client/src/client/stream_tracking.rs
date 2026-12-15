//! Live event stream cursor, positioned snapshot anchors, gap state, and tool refresh walk.

use super::{snapshot, tool_refresh_walk};
use crate::cursor::DurableCursor;
use crate::wire::SessionWireId;

/// Live-stream tracking and baseline recovery state for [`super::Client`].
#[derive(Debug, Default)]
pub(super) struct StreamTracking {
    pub(super) cursor: DurableCursor,
    pub(super) positions: snapshot::Positions,
    pub(super) gap_recovery_pending: bool,
    pub(super) service_stop_notice: Option<String>,
    pub(super) tool_refresh: Option<tool_refresh_walk::Walk>,
}

impl StreamTracking {
    /// Install a baseline position for `session`, record unsupported durable
    /// rows, and clear the pending stream-gap flag.
    pub(super) fn adopt_baseline(&mut self, session: &SessionWireId, unsupported: usize) {
        let baseline = self.positions.baseline.take().unwrap_or(0);
        self.cursor.adopt_baseline(session, baseline);
        self.cursor.presentation_unsupported(unsupported);
        self.gap_recovery_pending = false;
    }

    /// Drop cursor watermarks tracked for a forgotten or evicted session.
    pub(super) fn forget(&mut self, session: &SessionWireId) {
        self.cursor.forget(session);
    }

    /// Clear any active tool-refresh walk.
    pub(super) fn clear_tool_refresh(&mut self) {
        self.tool_refresh = None;
    }

    /// Whether a tool-refresh walk is currently active.
    pub(super) fn has_tool_refresh(&self) -> bool {
        self.tool_refresh.is_some()
    }

    /// Rows of the current baseline read from the server that cannot be drawn.
    pub(super) fn unsupported_rows(&self) -> usize {
        self.cursor.unsupported_rows()
    }
}
