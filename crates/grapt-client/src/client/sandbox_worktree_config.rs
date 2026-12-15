//! Native user consent targets only the exact read-only preview, once.
use super::prepared::{Accepted, Done, PreparedCall, Route, SelectionStamp, Step};
use super::*;

#[derive(Debug)]
pub(super) struct Preview {
    session: SessionWireId,
    path: String,
    /// The selection the preview was read in: any later one, even of the
    /// same Session again, needs a fresh preview.
    stamp: SelectionStamp,
}

impl<C: Connection> Client<C> {
    /// Build the read-only preview of the selected Session's missing
    /// worktree-config file.
    pub fn prepare_sandbox_worktree_config_preview(&mut self) -> Result<PreparedCall, ClientError> {
        // A refused or malformed new preview cannot leave an older target armed.
        self.sandbox_worktree_config_preview = None;
        let session = self.selected.clone().ok_or(ClientError::NoSelection)?;
        let route = Route::new(
            Operation::Session(SessionOperation::SandboxWorktreeConfigGet),
            Some(&session),
        );
        let stamp = self.selection_stamp;
        self.prepare_call(Step::SandboxPreview(session.clone(), stamp), route)
    }

    /// Arm consent for the previewed file, only in the selection the preview
    /// was read in.
    pub(super) fn accept_sandbox_preview(
        &mut self,
        (session, stamp): (SessionWireId, SelectionStamp),
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        let bytes = answer?;
        self.still_selected(
            stamp,
            "The selection changed before the preview arrived; run /sandbox worktree-config again.",
        )?;
        let preview = crate::wire::decode_sandbox_worktree_config(&bytes)?;
        if preview.missing {
            if let Some(path) = &preview.path {
                self.sandbox_worktree_config_preview = Some(Preview {
                    session,
                    path: path.clone(),
                    stamp,
                });
            }
        }
        Ok(Accepted::Done(Done::Sandbox(Box::new(preview))))
    }

    /// Build the creation explicit native `/sandbox worktree-config create
    /// confirm` consents to. Opening or closing the read-only preview never
    /// calls this method.
    pub fn prepare_sandbox_worktree_config_create(&mut self) -> Result<PreparedCall, ClientError> {
        // Consume before any effect: every outcome requires a fresh preview.
        // In particular, an uncertain transport reply never retries this POST.
        let preview =
            self.sandbox_worktree_config_preview
                .take()
                .ok_or(ClientError::InvalidInput(
                    "Preview with /sandbox worktree-config before confirming creation.",
                ))?;
        if !self.unmoved(preview.stamp) || self.selected.as_ref() != Some(&preview.session) {
            return Err(ClientError::InvalidInput(
                "Session changed; run /sandbox worktree-config again before confirming.",
            ));
        }
        let route = Route {
            body: Some(crate::wire::encode_sandbox_worktree_config_consent(
                &preview.path,
            )?),
            ..Route::new(
                Operation::Session(SessionOperation::SandboxWorktreeConfigCreate),
                Some(&preview.session),
            )
        };
        self.prepare_call(Step::SandboxCreate, route)
    }

    pub(super) fn accept_sandbox_create(
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        let created = crate::wire::decode_sandbox_worktree_config(&answer?)?;
        Ok(Accepted::Done(Done::Sandbox(Box::new(created))))
    }
}
