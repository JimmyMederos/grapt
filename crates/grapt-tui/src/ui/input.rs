//! The draft being written: the editor and the state that shapes what it
//! sends — folded pastes, attached images, completions, recall, the Vim
//! mode — and the outgoing queues behind it. Every change of what leaves
//! the composer passes through here, so a draft the user edited meanwhile
//! is never cleared or sent in their place.

use crate::editor::Editor as TextArea;

pub struct Input {
    pub composer: TextArea<'static>,
    /// Modal state, consulted only while the input mode is Vim.
    pub vim: crate::vim::Vim,
    pub mentions: crate::mentions::Mentions,
    pub slash: crate::slash::Completion,
    pub recall: crate::recall::Recall,
    pub pastes: crate::paste_fold::PasteFold,
    pub images: crate::images::Images,
    pub followups: crate::followups::Queue,
    pub sending: crate::sending::Sending,
    /// The prompt sent and not yet settled.
    pub pending: Option<String>,
    /// A shortcut asked the frame loop to hand the draft to `$VISUAL`.
    pub editor_requested: bool,
    pub(super) failed_draft: crate::failed_draft::FailedDraft,
}

impl Input {
    pub(super) fn new() -> Self {
        let mut composer = TextArea::default();
        composer.set_max_histories(128);
        // The editor retains logical coordinates; our presenter owns wrapping.
        composer.set_wrap_mode(ratatui_textarea::WrapMode::None);
        Self {
            composer,
            vim: Default::default(),
            mentions: Default::default(),
            slash: Default::default(),
            recall: Default::default(),
            pastes: Default::default(),
            images: Default::default(),
            followups: Default::default(),
            sending: Default::default(),
            pending: None,
            editor_requested: false,
            failed_draft: Default::default(),
        }
    }

    /// The draft as typed, folded paste chips included.
    pub fn draft(&self) -> String {
        self.composer.lines().join("\n")
    }

    /// A completion list is open over the draft.
    pub fn suggesting(&self) -> bool {
        self.mentions.visible() || self.slash.visible()
    }

    /// A recall search or a completion list owns the keys a draft would
    /// otherwise take.
    pub fn picking(&self) -> bool {
        self.recall.searching() || self.suggesting()
    }

    /// Insert `text` at the cursor as the user's own edit.
    pub fn insert(&mut self, text: &str) {
        self.composer.insert_str(text);
        self.recall.edited();
    }

    /// Offer the slash completion this draft and cursor now show.
    pub fn sync_slash(&mut self, enabled: bool) {
        let draft = self.draft();
        self.slash.sync(&draft, self.composer.cursor(), enabled);
    }

    /// Single choke point expanding folded paste chips into outgoing prompt text.
    /// Refuses orphaned/corrupted chip sentinels so raw tokens never reach the service.
    pub fn outgoing_draft(&self) -> Result<String, &'static str> {
        self.pastes.expand_checked(&self.draft())
    }

    /// Clear or replace the composer when its current (raw or expanded) text still
    /// matches `expected`, pruning any retired paste entries.
    pub fn replace_draft_if_unchanged(&mut self, expected: &str, replacement: &str) -> bool {
        let pastes = &self.pastes;
        let replaced = self.recall.replace_if_matches(
            |raw| raw == expected || pastes.expand_checked(raw).ok().as_deref() == Some(expected),
            replacement,
            &mut self.composer,
        );
        if replaced {
            let remaining = self.draft();
            self.pastes.prune(&remaining);
        }
        replaced
    }

    pub fn submission_accepted(&mut self, text: &str) -> bool {
        self.failed_draft.submitted(text);
        self.replace_draft_if_unchanged(text, "")
    }

    /// A Session switch: the draft's folded pastes are pruned to what it
    /// still holds, and a failed prompt is no longer restorable here.
    pub(super) fn leave_session(&mut self) {
        self.failed_draft = Default::default();
        let current = self.draft();
        self.pastes.prune(&current);
    }
}
