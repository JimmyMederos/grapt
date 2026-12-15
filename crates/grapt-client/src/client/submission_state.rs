//! Prompt input identity, held unconfirmed prompts, promoted inputs, and undo/rewind state.

use super::{held_input, prepared};
use crate::wire::{MessageWireId, SessionWireId, UndoSelection};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

/// Undo/redo preview and confirmation uncertainty state.
#[derive(Debug, Default)]
pub(super) struct UndoState {
    /// The session whose last restore went unconfirmed.
    pub(super) uncertain: Option<SessionWireId>,
    pub(super) review_open: bool,
    pub(super) preview: Option<UndoSelection>,
    /// Whether the preview is an undo or a redo.
    pub(super) direction: prepared::Direction,
}

/// Prompt submission custody, live input promotions, and undo/rewind recovery state.
pub(super) struct SubmissionState {
    /// Where a prompt's input id comes from ([`crate::input_ids`]).
    pub(super) input_ids: Option<Arc<dyn grapt_types::IdAuthority + Send + Sync>>,
    /// Unresolved submissions retain their original text and identity per session.
    pub(super) pending: BTreeMap<SessionWireId, held_input::PendingPrompt>,
    /// User rows appended by live promotion since selecting this session.
    pub(super) promoted_inputs: VecDeque<MessageWireId>,
    /// Set when a submission's reply was lost and the session showed it.
    pub(super) recovered: bool,
    pub(super) rewind_uncertain: Option<SessionWireId>,
    pub(super) undo: UndoState,
}

impl std::fmt::Debug for SubmissionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubmissionState")
            .field("input_ids", &self.input_ids.is_some())
            .field("pending", &self.pending)
            .field("promoted_inputs", &self.promoted_inputs)
            .field("recovered", &self.recovered)
            .field("rewind_uncertain", &self.rewind_uncertain)
            .field("undo", &self.undo)
            .finish()
    }
}

impl Default for SubmissionState {
    fn default() -> Self {
        Self {
            input_ids: crate::input_ids::ClientInputIds::seed()
                .map(|ids| Arc::new(ids) as Arc<dyn grapt_types::IdAuthority + Send + Sync>),
            pending: BTreeMap::new(),
            promoted_inputs: VecDeque::new(),
            recovered: false,
            rewind_uncertain: None,
            undo: UndoState::default(),
        }
    }
}

impl SubmissionState {
    /// Drop held submission, rewind, and undo custody for a deleted session.
    pub(super) fn forget_session(&mut self, session: &SessionWireId) {
        self.pending.remove(session);
        if self.rewind_uncertain.as_ref() == Some(session) {
            self.rewind_uncertain = None;
        }
        if self.undo.uncertain.as_ref() == Some(session) {
            self.undo = UndoState::default();
        }
    }

    /// Clear promoted input ids scoped to the selected session.
    pub(super) fn clear_promoted(&mut self) {
        self.promoted_inputs.clear();
    }

    /// Whether `session` still holds an unconfirmed prompt submission.
    pub(super) fn has_pending(&self, session: &SessionWireId) -> bool {
        self.pending.contains_key(session)
    }
}
