//! Native file undo and redo keep the exact preview across uncertain
//! transport replies. Redo re-applies what the most recent undo restored,
//! through the same review, apply and reconcile steps.
use super::prepared::{Accepted, Done, PreparedCall, Restore, Route, SelectionStamp, Step};
use super::*;

/// Which way a file restore goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Direction {
    /// Back to the files before the last turn's edits.
    #[default]
    Undo,
    /// Forward again, to the files the last undo replaced.
    Redo,
}

impl Direction {
    fn preview(self) -> Operation {
        match self {
            Self::Undo => Operation::SessionUndoPreview,
            Self::Redo => Operation::SessionRedoPreview,
        }
    }

    fn apply(self) -> Operation {
        match self {
            Self::Undo => Operation::SessionUndo,
            Self::Redo => Operation::SessionRedo,
        }
    }

    /// The slash command that reviews it.
    fn command(self) -> &'static str {
        match self {
            Self::Undo => "/undo",
            Self::Redo => "/redo",
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Self::Undo => "File undo",
            Self::Redo => "File redo",
        }
    }
}

impl<C: Connection> Client<C> {
    pub fn visible_file_undo(&self) -> Option<&crate::wire::UndoSelection> {
        self.undo.preview.as_ref().filter(|preview| {
            self.undo.review_open && self.selected.as_ref() == Some(&preview.session)
        })
    }

    /// Build `/undo`: the preview of the files the last turn changed.
    /// Nothing is reviewed until the preview is answered.
    pub fn prepare_file_undo(&mut self) -> Result<PreparedCall, ClientError> {
        self.prepare_file_restore(Direction::Undo)
    }

    /// Build `/redo`: the preview of the files the most recent undo
    /// replaced. Nothing is reviewed until the preview is answered.
    pub fn prepare_file_redo(&mut self) -> Result<PreparedCall, ClientError> {
        self.prepare_file_restore(Direction::Redo)
    }

    fn prepare_file_restore(&mut self, direction: Direction) -> Result<PreparedCall, ClientError> {
        if self.undo.uncertain.is_some() {
            return Err(ClientError::UndoUnconfirmed);
        }
        if self.rewind_uncertain.is_some() {
            return Err(ClientError::RewindUnconfirmed);
        }
        let session = self.selected.clone().ok_or(ClientError::NoSelection)?;
        if self.pending.contains_key(&session) {
            return Err(ClientError::Unconfirmed);
        }
        let route = Route {
            body: Some(b"{}".to_vec()),
            ..Route::new(direction.preview(), Some(&session))
        };
        let stamp = self.selection_stamp;
        self.prepare_call(Step::UndoPreview(session.clone(), stamp, direction), route)
    }

    /// Install the preview for review, while its Session is still selected.
    pub(super) fn accept_undo_preview(
        &mut self,
        (session, stamp, direction): (SessionWireId, SelectionStamp, Direction),
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        let bytes = answer?;
        let moved = match direction {
            Direction::Undo => {
                "The selection changed before its file undo was read; run /undo again."
            }
            Direction::Redo => {
                "The selection changed before its file redo was read; run /redo again."
            }
        };
        self.still_selected(stamp, moved)?;
        let selected = crate::wire::decode_undo_preview(&bytes)?;
        if selected.session != session {
            return Err(ClientError::Body {
                operation: direction.preview().operation_id(),
                reason: "file restore preview names another Session".into(),
            });
        }
        let coverage = if selected.incomplete_patches > 0 {
            format!(" {} partial patch calls: only confirmed applied operations are included; inspect other files.", selected.incomplete_patches)
        } else {
            String::new()
        };
        let next = match direction {
            Direction::Undo => "Use /undo apply to restore these files; /redo can re-apply them after.",
            Direction::Redo => "Use /redo apply to re-apply the undone edits; it refuses if any of these files changed since the undo.",
        };
        let note = selected
            .note
            .as_ref()
            .map(|note| format!(" {note}"))
            .unwrap_or_default();
        let summary = format!(
            "{}: {} writes, {} deletes. {}.{coverage}{note} {next} Conversation stays unchanged.",
            direction.noun(),
            selected.writes,
            selected.deletes,
            selected.paths.join(", "),
        );
        self.undo.preview = Some(selected);
        self.undo.direction = direction;
        self.undo.review_open = true;
        Ok(Accepted::Done(Done::Reported(summary)))
    }

    /// Build `/undo apply` for the reviewed preview of the selected Session.
    pub fn prepare_apply_file_undo(&mut self) -> Result<PreparedCall, ClientError> {
        self.prepare_apply_file_restore(Direction::Undo)
    }

    /// Build `/redo apply` for the reviewed redo preview of the selected
    /// Session.
    pub fn prepare_apply_file_redo(&mut self) -> Result<PreparedCall, ClientError> {
        self.prepare_apply_file_restore(Direction::Redo)
    }

    fn prepare_apply_file_restore(
        &mut self,
        direction: Direction,
    ) -> Result<PreparedCall, ClientError> {
        let refused = |reason: String| ClientError::Body {
            operation: direction.apply().operation_id(),
            reason,
        };
        let selected = self.undo.preview.as_ref().ok_or_else(|| {
            refused(format!(
                "Use {} to review the files first.",
                direction.command()
            ))
        })?;
        // A reviewed undo is never applied as a redo, nor the reverse.
        if self.undo.direction != direction {
            return Err(refused(format!(
                "The reviewed files are for {}; use {} apply, or run {} to review again.",
                self.undo.direction.command(),
                self.undo.direction.command(),
                direction.command()
            )));
        }
        if self.selected.as_ref() != Some(&selected.session) {
            return Err(refused(
                "Select the Session whose file restore you reviewed.".into(),
            ));
        }
        if self.pending.contains_key(&selected.session) {
            return Err(ClientError::Unconfirmed);
        }
        let restore = Restore {
            body: crate::wire::encode_undo(selected)?,
            session: selected.session.clone(),
            stamp: self.selection_stamp,
            retried: false,
            direction,
        };
        self.restore_step(restore)
    }

    /// Apply the restore. The server reconciles the checkpoint target
    /// through its journal, so one uncertain answer retries the identical
    /// reviewed target. Only a verified journal receipt clears the
    /// uncertainty, even when the retry is refused or never sent.
    pub(super) fn accept_undo(
        &mut self,
        mut restore: Restore,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        let bytes = match answer {
            Ok(bytes) => bytes,
            Err(error) if !restore.retried && submission::uncertain(&error) => {
                self.undo.uncertain = Some(restore.session.clone());
                // No retry once another selection followed.
                if !self.unmoved(restore.stamp) {
                    return Err(ClientError::UndoUnconfirmed);
                }
                restore.retried = true;
                return self.restore_step(restore).map(Accepted::Next);
            }
            Err(error) => {
                if self.undo.uncertain.is_some() || submission::uncertain(&error) {
                    self.undo.uncertain = Some(restore.session);
                    return Err(ClientError::UndoUnconfirmed);
                }
                return Err(error);
            }
        };
        let receipt = self
            .undo
            .preview
            .as_ref()
            .filter(|preview| preview.session == restore.session)
            .map(|preview| crate::wire::decode_undone(&bytes, preview));
        let Some(Ok(receipt)) = receipt else {
            self.undo.uncertain = Some(restore.session);
            return Err(ClientError::UndoUnconfirmed);
        };
        self.undo.uncertain = None;
        self.undo.review_open = false;
        // Retain the immutable preview so another explicit apply can reconcile
        // the same terminal journal receipt; it cannot restore another turn.
        Ok(Accepted::Done(Done::Reported(receipt.message)))
    }

    fn restore_step(&mut self, restore: Restore) -> Result<PreparedCall, ClientError> {
        let session = restore.session.clone();
        let route = Route {
            body: Some(restore.body.clone()),
            ..Route::new(restore.direction.apply(), Some(&session))
        };
        self.prepare_call(Step::Undo(Box::new(restore)), route)
    }
}
