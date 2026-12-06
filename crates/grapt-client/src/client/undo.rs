//! Native file undo keeps the exact preview across uncertain transport replies.
use super::prepared::{Accepted, Done, PreparedCall, Restore, Route, SelectionStamp, Step};
use super::*;

impl<C: Connection> Client<C> {
    pub fn visible_file_undo(&self) -> Option<&crate::wire::UndoSelection> {
        self.undo.preview.as_ref().filter(|preview| {
            self.undo.review_open && self.selected.as_ref() == Some(&preview.session)
        })
    }

    /// Build `/undo`: the preview of the files the last turn changed.
    /// Nothing is reviewed until the preview is answered.
    pub fn prepare_file_undo(&mut self) -> Result<PreparedCall, ClientError> {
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
            ..Route::new(Operation::SessionUndoPreview, Some(&session))
        };
        let stamp = self.selection_stamp;
        self.prepare_call(Step::UndoPreview(session.clone(), stamp), route)
    }

    /// Install the preview for review, while its Session is still selected.
    pub(super) fn accept_undo_preview(
        &mut self,
        (session, stamp): (SessionWireId, SelectionStamp),
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        let bytes = answer?;
        self.still_selected(
            stamp,
            "The selection changed before its file undo was read; run /undo again.",
        )?;
        let selected = crate::wire::decode_undo_preview(&bytes)?;
        if selected.session != session {
            return Err(ClientError::Body {
                operation: Operation::SessionUndoPreview.operation_id(),
                reason: "file undo preview names another Session".into(),
            });
        }
        let coverage = if selected.incomplete_patches > 0 {
            format!(" {} partial patch calls: only confirmed applied operations are included; inspect other files.", selected.incomplete_patches)
        } else {
            String::new()
        };
        let summary = format!("File undo: {} writes, {} deletes. {}.{} Use /undo apply to restore these files. Conversation stays unchanged.", selected.writes, selected.deletes, selected.paths.join(", "), coverage);
        self.undo.preview = Some(selected);
        self.undo.review_open = true;
        Ok(Accepted::Done(Done::Reported(summary)))
    }

    /// Build `/undo apply` for the reviewed preview of the selected Session.
    pub fn prepare_apply_file_undo(&mut self) -> Result<PreparedCall, ClientError> {
        let selected = self
            .undo
            .preview
            .as_ref()
            .ok_or_else(|| ClientError::Body {
                operation: Operation::SessionUndo.operation_id(),
                reason: "Use /undo to review the files first.".into(),
            })?;
        if self.selected.as_ref() != Some(&selected.session) {
            return Err(ClientError::Body {
                operation: Operation::SessionUndo.operation_id(),
                reason: "Select the Session whose file undo you reviewed.".into(),
            });
        }
        if self.pending.contains_key(&selected.session) {
            return Err(ClientError::Unconfirmed);
        }
        let restore = Restore {
            body: crate::wire::encode_undo(selected)?,
            session: selected.session.clone(),
            stamp: self.selection_stamp,
            retried: false,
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
            ..Route::new(Operation::SessionUndo, Some(&session))
        };
        self.prepare_call(Step::Undo(Box::new(restore)), route)
    }
}
