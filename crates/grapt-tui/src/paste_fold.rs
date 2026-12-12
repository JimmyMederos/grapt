//! Sheet 8 big-paste folding: pastes over 10 lines fold into a non-pink chip
//! (`≡ pasted N lines`) while preserving full text on submit and Ctrl+O preview.
use crate::editor::Editor;

/// Pastes strictly over this many lines fold into a chip in the composer.
pub const PASTE_FOLD_LINES: usize = 10;

const CHIP_OPEN: char = '⟦';
const CHIP_CLOSE: char = '⟧';

#[derive(Default)]
pub struct PasteFold {
    next_id: usize,
    entries: Vec<(usize, usize, String)>,
}

impl PasteFold {
    /// Fold pastes with more than [`PASTE_FOLD_LINES`] lines into a compact token.
    pub fn try_fold(&mut self, text: &str) -> Option<String> {
        let lines = text.lines().count();
        if lines <= PASTE_FOLD_LINES {
            return None;
        }
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.entries.push((id, lines, text.to_owned()));
        Some(token(id, lines))
    }

    /// Expand every live paste chip token in `draft` back to its full pasted text.
    pub fn expand(&self, draft: &str) -> String {
        if self.entries.is_empty() || !draft.contains(CHIP_OPEN) {
            return draft.to_owned();
        }
        let mut out = draft.to_owned();
        for (id, lines, body) in &self.entries {
            let tok = token(*id, *lines);
            if out.contains(&tok) {
                out = out.replace(&tok, body);
            }
        }
        out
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

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Total expanded byte length of `draft` + an incoming paste of `extra_len` bytes.
    pub fn expanded_len(&self, draft: &str) -> usize {
        self.expand(draft).len()
    }
}

fn token(id: usize, lines: usize) -> String {
    format!("{CHIP_OPEN}≡ pasted {lines} lines #{id}{CHIP_CLOSE}")
}

/// Parse a chip token slice (`⟦≡ pasted 120 lines #1⟧`) into display text (`≡ pasted 120 lines`).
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

    #[test]
    fn folds_over_ten_lines_expands_on_submit_and_deletes_atomically() {
        let mut fold = PasteFold::default();
        assert!(fold.try_fold("1\n2\n3\n4\n5\n6\n7\n8\n9\n10").is_none());

        let big = (1..=12)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let tok = fold.try_fold(&big).unwrap_or_default();
        assert!(display_chip(&tok).as_deref() == Some("≡ pasted 12 lines"));

        let draft = format!("why does this fail? {tok} started today");
        assert!(fold.has_chips(&draft));
        assert_eq!(
            fold.expand(&draft),
            format!("why does this fail? {big} started today")
        );
        assert!(fold.preview_lines(&draft).is_some());

        let mut editor = Editor::new(Vec::new());
        editor.insert_str("hi ");
        editor.insert_str(&tok);
        assert!(backspace_chip(&mut editor));
        assert_eq!(editor.lines().join("\n"), "hi ");
        fold.prune(&editor.lines().join("\n"));
        assert!(!fold.has_chips(&editor.lines().join("\n")));
    }
}
