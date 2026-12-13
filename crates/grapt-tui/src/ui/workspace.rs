//! Where this window works and who else works there: the directory and its
//! branch, StateEngine's projects and seats, a seat viewed in place of the
//! local conversation with the messages sent to seats, and the mail and
//! continuity levels the footer reports. The header, strip and footer read
//! all of it, so every change moves the revision the presenter repaints on.

use crate::subagents::seat_view::{Outbox, SeatView};

pub struct Workspace {
    pub directory: Option<String>,
    pub git_branch: Option<String>,
    /// The user's home, which the header shortens to `~`.
    pub(crate) home_dir: Option<String>,
    pub repository_status: Option<String>,
    /// StateEngine's projects and the workspace project's seats.
    pub stateengine: crate::backend::stateengine::StateEngineSnapshot,
    /// The StateEngine seat shown in place of the local conversation.
    pub seat_view: Option<SeatView>,
    /// Messages sent to seats whose outcome has not arrived.
    pub seat_outbox: Outbox,
    pub mail_recovery: crate::mail_status::Recovery,
    pub mail_attention: Option<grapt_api::wire::MailAttentionInfo>,
    /// StateEngine continuity's level; `None` is unknown and shows nothing.
    pub continuity_attention: Option<grapt_api::wire::ContinuityAttentionInfo>,
}

impl Default for Workspace {
    fn default() -> Self {
        Self {
            directory: None,
            git_branch: None,
            home_dir: std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|value| value.to_string_lossy().into_owned())
                .filter(|value| !value.is_empty()),
            repository_status: None,
            stateengine: Default::default(),
            seat_view: None,
            seat_outbox: Default::default(),
            mail_recovery: Default::default(),
            mail_attention: None,
            continuity_attention: None,
        }
    }
}

impl Workspace {
    /// Work in `directory`; the branch read for the old one no longer
    /// applies. True when the directory changed.
    pub fn move_to(&mut self, directory: Option<&str>) -> bool {
        if self.directory.as_deref() == directory {
            return false;
        }
        self.directory = directory.map(str::to_owned);
        self.git_branch = None;
        true
    }

    /// Work in `directory` on `branch`, as the last view read them; true
    /// when either changed.
    pub fn locate(&mut self, directory: Option<&str>, branch: Option<String>) -> bool {
        let moved = self.move_to(directory);
        let branched = self.git_branch != branch;
        self.git_branch = branch;
        moved || branched
    }

    /// Age the mail recovery against the mail level now reported; true when
    /// what it shows changed.
    pub fn advance_mail(&mut self, now: std::time::Duration) -> bool {
        let attention = self.mail_attention;
        self.mail_recovery.advance(attention, now)
    }

    /// Who the composer's messages reach while a seat is viewed.
    pub fn viewed_seat(&self) -> Option<&str> {
        self.seat_view.as_ref().map(|view| view.name.as_str())
    }
}
