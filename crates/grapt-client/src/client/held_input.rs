//! A prompt held under its identity until the service confirms it, and the
//! payloads of the prepared steps that send or confirm it.
use crate::wire::{SessionWireId, SubmissionOrigin};
use grapt_api::wire::WireId;
use grapt_types::MessageId;

/// A prompt whose delivery is not yet confirmed, kept with its identity.
pub(super) struct PendingPrompt {
    pub(super) text: String,
    pub(super) files: Vec<grapt_api::wire::PromptInputFileAttachmentDto>,
    pub(super) id: WireId<MessageId>,
    pub(super) origin: SubmissionOrigin,
}

impl std::fmt::Debug for PendingPrompt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingPrompt")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// A held prompt the service may already have, and what confirming it means.
#[derive(Debug)]
pub(super) struct Check {
    pub(super) session: SessionWireId,
    pub(super) id: WireId<MessageId>,
    pub(super) text: String,
    pub(super) origin: SubmissionOrigin,
    /// An edit is refused whether or not the original landed.
    pub(super) edit: bool,
}

impl Check {
    pub(super) fn pending_holds(&self, bytes: &[u8]) -> bool {
        crate::wire::pending_holds_input(bytes, &self.session, &self.id, &self.text, self.origin)
            .unwrap_or(false)
    }

    pub(super) fn history_holds(&self, bytes: &[u8]) -> bool {
        crate::wire::history_holds_input(bytes, &self.id, &self.text, self.origin.startup())
            .unwrap_or(false)
    }
}

/// A prompt waiting for its answer.
#[derive(Debug)]
pub(super) struct Prompt {
    pub(super) session: SessionWireId,
    pub(super) prompt: PendingPrompt,
    /// For an exact retry, whether it may clear the composer that asked.
    pub(super) retry: Option<bool>,
}

/// A confirmation read waiting for its answer.
#[derive(Debug)]
pub(super) struct Confirm {
    pub(super) check: Check,
    /// The history read, after the pending read did not confirm it.
    pub(super) history: bool,
    pub(super) retry: Option<bool>,
}
