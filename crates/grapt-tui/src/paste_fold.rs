//! Sheet 8 big-paste folding: pastes over 10 lines fold into a non-pink chip
//! (`≡ pasted N lines`) using Private-Use Area sentinels so user input cannot
//! forge or recursively trigger expansion.
use crate::editor::Editor;

/// Pastes strictly over this many lines fold into a chip in the composer.
pub const PASTE_FOLD_LINES: usize = 10;

/// Unicode internal noncharacter sentinels (U+FDD0..=U+FDEF are permanently
/// reserved for application-internal use and never collide with Nerd Font PUA glyphs).
pub const CHIP_OPEN: char = '\u{FDD0}';
pub const CHIP_CLOSE: char = '\u{FDD1}';

pub const ORPHAN_CHIP_ERROR: &str =
    "Folded paste chip is incomplete or stale; delete or re-paste it.";

#[derive(Default)]
pub struct PasteFold {
    next_id: usize,
    entries: Vec<(usize, usize, String)>,
}

/// Remove PUA chip sentinels from untrusted user/clipboard text so tokens cannot be forged.
pub fn strip_sentinels(text: &str) -> String {
    if !text.contains([CHIP_OPEN, CHIP_CLOSE]) {
        return text.to_owned();
    }
    text.chars()
        .filter(|&ch| ch != CHIP_OPEN && ch != CHIP_CLOSE)
        .collect()
}

impl PasteFold {
    /// Fold pastes with more than [`PASTE_FOLD_LINES`] lines into a compact token.
    pub fn try_fold(&mut self, text: &str) -> Option<String> {
        let clean = strip_sentinels(text);
        let lines = clean.lines().count();
        if lines <= PASTE_FOLD_LINES {
            return None;
        }
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.entries.push((id, lines, clean));
        Some(token(id, lines))
    }

    /// Single-pass, non-recursive expansion of every folded paste chip in `draft`.
    /// Returns `Err` if `draft` contains an orphaned, split, or unknown chip sentinel
    /// so raw chip tokens never leak to the model or service.
    pub fn expand_checked(&self, draft: &str) -> Result<String, &'static str> {
        if !draft.contains([CHIP_OPEN, CHIP_CLOSE]) {
            return Ok(draft.to_owned());
        }
        let mut out = String::with_capacity(draft.len());
        let mut rest = draft;
        while let Some(open) = rest.find(CHIP_OPEN) {
            let prefix = &rest[..open];
            if prefix.contains(CHIP_CLOSE) {
                return Err(ORPHAN_CHIP_ERROR);
            }
            out.push_str(prefix);
            let after_open = &rest[open + CHIP_OPEN.len_utf8()..];
            let Some(close) = after_open.find(CHIP_CLOSE) else {
                return Err(ORPHAN_CHIP_ERROR);
            };
            let inside = &after_open[..close];
            if inside.contains(CHIP_OPEN) {
                return Err(ORPHAN_CHIP_ERROR);
            }
            let Some(id) = parse_token_id(inside) else {
                return Err(ORPHAN_CHIP_ERROR);
            };
            let Some((_, _, body)) = self.entries.iter().find(|(eid, _, _)| *eid == id) else {
                return Err(ORPHAN_CHIP_ERROR);
            };
            // Single-pass: body is appended literally and never re-scanned.
            out.push_str(body);
            rest = &after_open[close + CHIP_CLOSE.len_utf8()..];
        }
        if rest.contains(CHIP_CLOSE) {
            return Err(ORPHAN_CHIP_ERROR);
        }
        out.push_str(rest);
        Ok(out)
    }

    /// Drop stored entries whose tokens are no longer in `draft`.
    pub fn prune(&mut self, draft: &str) {
        self.entries
            .retain(|(id, lines, _)| draft.contains(&token(*id, *lines)));
    }

    /// Whether `draft` currently contains at least one folded paste chip.
    pub fn has_chips(&self, draft: &str) -> bool {
        self.entries
            .iter()
            .any(|(id, lines, _)| draft.contains(&token(*id, *lines)))
    }

    /// Preview lines for the latest folded paste still present in `draft` (`Ctrl+O`).
    pub fn preview_lines(&self, draft: &str) -> Option<Vec<String>> {
        let (_, lines, body) = self
            .entries
            .iter()
            .rev()
            .find(|(id, lines, _)| draft.contains(&token(*id, *lines)))?;
        let mut out = vec![format!("Pasted snippet ({lines} lines) · Esc closes")];
        out.push(String::new());
        out.extend(body.lines().take(400).map(str::to_owned));
        if *lines > 400 {
            out.push(format!("… {} more lines", lines.saturating_sub(400)));
        }
        Some(out)
    }

    /// Expanded byte length of `draft` (for `MAX_DRAFT` admission checks).
    pub fn expanded_len(&self, draft: &str) -> usize {
        self.expand_checked(draft).map_or(draft.len(), |s| s.len())
    }
}

fn token(id: usize, lines: usize) -> String {
    format!("{CHIP_OPEN}≡ pasted {lines} lines #{id}{CHIP_CLOSE}")
}

fn parse_token_id(inside: &str) -> Option<usize> {
    let (label, id_part) = inside.rsplit_once(" #")?;
    if !label.starts_with("≡ pasted ") || id_part.is_empty() {
        return None;
    }
    id_part.parse::<usize>().ok()
}

/// Parse a chip token slice (`\u{E000}≡ pasted 120 lines #1\u{E001}`) into display text (`≡ pasted 120 lines`).
pub fn display_chip(raw_token: &str) -> Option<String> {
    let inner = raw_token
        .strip_prefix(CHIP_OPEN)?
        .strip_suffix(CHIP_CLOSE)?;
    let (label, id_part) = inner.rsplit_once(" #")?;
    if !label.starts_with("≡ pasted ")
        || id_part.is_empty()
        || !id_part.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    Some(label.to_owned())
}

/// If the composer cursor sits immediately after a folded-paste chip, remove the
/// whole chip in one `Backspace` press.
pub fn backspace_chip(editor: &mut Editor<'static>) -> bool {
    let ratatui_textarea::DataCursor(row, col) = editor.cursor();
    let Some(line) = editor.lines().get(row) else {
        return false;
    };
    let before: String = line.chars().take(col).collect();
    if !before.ends_with(CHIP_CLOSE) {
        return false;
    }
    let Some(open_byte) = before.rfind(CHIP_OPEN) else {
        return false;
    };
    let candidate = &before[open_byte..];
    if display_chip(candidate).is_none() {
        return false;
    }
    let chip_chars = candidate.chars().count();
    editor.edit(|area| {
        for _ in 0..chip_chars {
            area.delete_char();
        }
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{backend::Command, keys, ui::Ui};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn twelve_lines() -> String {
        (1..=12)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn folds_over_ten_lines_expands_single_pass_and_rejects_orphans(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut fold = PasteFold::default();
        assert!(fold.try_fold("1\n2\n3\n4\n5\n6\n7\n8\n9\n10").is_none());

        let big = twelve_lines();
        let tok1 = fold.try_fold(&big).ok_or("expected fold")?;
        assert_eq!(display_chip(&tok1).as_deref(), Some("≡ pasted 12 lines"));

        // P2-2: pasted body containing raw sentinels is stripped so no forged/recursive expansion occurs.
        let forged_body = format!("{big}\n{tok1}");
        let tok2 = fold.try_fold(&forged_body).ok_or("expected fold 2")?;
        let expanded = fold.expand_checked(&tok2)?;
        assert!(!expanded.contains(CHIP_OPEN) && !expanded.contains(CHIP_CLOSE));

        // Orphaned or truncated sentinel returns Err rather than leaking raw token text.
        assert!(fold
            .expand_checked(&format!("broken {CHIP_OPEN}≡ pasted 12 lines"))
            .is_err());
        assert!(fold.expand_checked(&token(999, 12)).is_err());

        // Atomic Backspace removal.
        let mut editor = Editor::new(Vec::new());
        editor.insert_str("hi ");
        editor.insert_str(&tok1);
        assert!(backspace_chip(&mut editor));
        assert_eq!(editor.lines().join("\n"), "hi ");
        fold.prune(&editor.lines().join("\n"));
        assert!(!fold.has_chips(&editor.lines().join("\n")));
        Ok(())
    }

    #[test]
    fn submission_accepted_clears_folded_chip_and_followup_expands_it(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let big = twelve_lines();
        let mut ui = Ui::new(false);
        ui.session.edit().prompt_ready = true;
        ui.input.composer.insert_str("why? ");
        assert!(crate::ui_ops::paste::insert_paste(&big, &mut ui));
        let sent = ui.input.outgoing_draft()?;
        assert_eq!(sent, format!("why? {big}"));

        // P1-1 regression witness: submission_accepted clears the folded chip in the composer.
        assert!(ui.input.submission_accepted(&sent));
        assert_eq!(
            crate::ui::draft(&ui),
            "",
            "composer must be cleared after expanded folded paste is accepted"
        );
        assert!(!ui.input.pastes.has_chips(&crate::ui::draft(&ui)));

        // P1-2 regression witness: Tab follow-up expands the folded paste and clears composer.
        let ses = grapt_client::wire::session_id("ses_run")?;
        ui.session_update(Some(ses.clone()), true);
        ui.input
            .followups
            .observe(Some(ses), None, true, Some(true));
        ui.input.composer.insert_str("followup: ");
        assert!(crate::ui_ops::paste::insert_paste(&big, &mut ui));
        assert!(crate::ui_ops::followups::key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            &mut ui,
        ));
        let queued = ui.input.followups.latest().ok_or("queued followup")?;
        assert_eq!(queued.request.text, format!("followup: {big}"));
        assert_eq!(crate::ui::draft(&ui), "");

        // P1-2 regression witness: session switch preserves live paste entries for surviving draft.
        assert!(crate::ui_ops::paste::insert_paste(&big, &mut ui));
        ui.session_update(Some(grapt_client::wire::session_id("ses_other")?), false);
        assert_eq!(ui.input.outgoing_draft()?, big);

        // P2-3 regression witness: Ctrl+O in Paused startup runs StartupRead, not paste preview.
        let (backend, rx, _) = crate::test_support::backend();
        ui.launch.readiness = crate::launch::Readiness::Paused;
        keys::handle_key(
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            &mut ui,
            &backend,
        )?;
        assert!(matches!(rx.try_recv()?, Command::StartupRead));
        assert!(ui.modal.is_none());

        // Non-current submission acceptance clears the folded chip too.
        let mut ui_nc = Ui::new(false);
        ui_nc.input.composer.insert_str("why? ");
        assert!(crate::ui_ops::paste::insert_paste(&big, &mut ui_nc));
        let sent_nc = ui_nc.input.outgoing_draft()?;
        assert!(crate::ui_ops::sending::submission(
            &mut ui_nc,
            (
                sent_nc,
                crate::backend::SubmissionSettlement::Accepted(grapt_client::wire::session_id(
                    "ses_nc"
                )?),
                true,
            ),
            false,
        ));
        assert_eq!(crate::ui::draft(&ui_nc), "");

        // settle_sent_command clears the folded chip too.
        let mut ui_cmd = Ui::new(false);
        ui_cmd.input.composer.insert_str("cmd ");
        assert!(crate::ui_ops::paste::insert_paste(&big, &mut ui_cmd));
        let sent_cmd = ui_cmd.input.outgoing_draft()?;
        assert!(ui_cmd.settle_sent_command(&sent_cmd));
        assert_eq!(crate::ui::draft(&ui_cmd), "");
        Ok(())
    }
}
