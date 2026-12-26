//! Immediate family presentation.
// Copyright 2025 OpenAI. Apache-2.0; modified for bounded recent rows and a
// ticketed attachment acknowledgement. The shared Client still owns all controls.
use crate::ids::Preview;
use grapt_client::{wire::SessionWireId, SharedSlice};
use std::collections::VecDeque;

const MEMBERS: usize = 16;
pub(crate) const RECENT_ROWS: usize = 32;

#[derive(Default)]
pub struct Views {
    recent: VecDeque<Preview>,
    /// The Select command whose view the UI waits for.
    pub(crate) pending: Option<crate::ids::CommandId>,
}

impl Views {
    pub fn forget(&mut self, id: &SessionWireId) {
        self.recent.retain(|entry| &entry.session != id);
    }
    pub fn warm(&mut self, preview: Preview) {
        self.recent.retain(|old| old.session != preview.session);
        self.recent.push_back(Preview {
            session: preview.session,
            rows: preview
                .rows
                .into_iter()
                .rev()
                .take(RECENT_ROWS)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect(),
        });
        while self.recent.len() > MEMBERS {
            self.recent.pop_front();
        }
    }

    pub(crate) fn rows(&self, session: &SessionWireId) -> Vec<SharedSlice> {
        self.recent
            .iter()
            .find(|p| &p.session == session)
            .map(|p| p.rows.clone())
            .unwrap_or_default()
    }

    pub fn loading(&self) -> bool {
        self.pending.is_some()
    }

    /// Only the newest requested attachment can restore controls or replace rows.
    pub fn accept(&mut self, selection: Option<crate::ids::CommandId>) -> bool {
        if self.pending.is_none() {
            return true;
        }
        if self.pending != selection {
            return false;
        }
        self.pending = None;
        true
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        backend::{Backend, Command},
        ui::Ui,
    };
    use grapt_client::wire::session_id;
    #[test]
    fn a_late_attachment_cannot_unlock_a_newer_view_or_consume_its_draft(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (commands, rx) = crate::command_channel();
        let updates = crate::backend::Handoff::default();
        let (wake, _) = std::sync::mpsc::sync_channel(1);
        let backend = Backend {
            commands,
            updates,
            wake,
        };
        let mut ui = Ui::new(false);
        ui.input.composer.insert_str("human draft");
        crate::ui_ops::views::select_view(&mut ui, &backend, session_id("ses_a")?)?;
        let (first, Command::Select(_)) = rx.try_envelope()? else {
            return Err("first select".into());
        };
        crate::ui_ops::views::select_view(&mut ui, &backend, session_id("ses_b")?)?;
        let (second, Command::Select(_)) = rx.try_envelope()? else {
            return Err("second select".into());
        };
        ui.navigation.scroll(40_000);
        assert_eq!(ui.advance_history(), None);
        assert_eq!(ui.transcript.scroll, 0);
        assert!(!ui.views.accept(Some(first)));
        assert!(ui.views.loading());
        assert!(!ui.launch.readiness.can_submit());
        assert!(
            ui.permissions.permission.is_none()
                && ui.session.model.is_none()
                && !ui.session.prompt_ready
        );
        assert_eq!(ui.input.composer.lines().join("\n"), "human draft");
        assert!(ui.views.accept(Some(second)));
        assert!(!ui.views.loading());
        assert_eq!(ui.advance_history(), None);
        assert_eq!(
            ui.transcript.scroll, 40_000,
            "attachment preserves queued scroll intent"
        );
        Ok(())
    }
}
