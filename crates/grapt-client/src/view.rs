//! Shared presentation helpers for protocol-backed terminal clients.

mod queued_input;
pub use queued_input::lines as queued_input_lines;

mod approval {
    //! Semantic patch roles shared by approval review rows.
    use crate::style::{Style, Token};

    // Retained from SC-TUI-05.
    // Apache-2.0, Copyright 2025 OpenAI (licenses/openai-codex/).
    pub(super) fn patch_style(line: &str) -> Style {
        if line.starts_with("+++ ")
            || line.starts_with("--- ")
            || line.starts_with("@@")
            || line.starts_with("***")
        {
            Style::token(Token::Accent)
        } else if line.starts_with('+') {
            Style::token(Token::DiffAdd)
        } else if line.starts_with('-') {
            Style::token(Token::DiffDel)
        } else if line.starts_with('\\') {
            Style::token(Token::Muted)
        } else {
            Style::PLAIN
        }
    }

    #[cfg(test)]
    mod tests;
}
pub mod permission;
pub mod status;
mod workspace_diff {
    //! Shared read-only presentation of the backend workspace diff snapshot.
    use super::visible;
    use crate::client::{Client, Connection};
    pub fn lines<C: Connection>(client: &Client<C>, width: usize) -> Vec<String> {
        let mut lines = vec!["WORKSPACE DIFF".to_owned()];
        let notice;
        let text = match client.workspace_diff() {
            Ok(Some(diff)) if !diff.is_git => "Not inside a Git repository.",
            Ok(Some(diff)) if diff.text.is_empty() => "No staged, unstaged or untracked changes.",
            Ok(Some(diff)) => diff.text.as_str(),
            Ok(None) => "Diff not read.",
            Err(error) => {
                notice = error.to_string();
                &notice
            }
        };
        for line in text.lines() {
            lines.extend(crate::cells::wrap(&visible(line), width));
        }
        lines
    }
}
pub use workspace_diff::lines as workspace_diff_lines;
mod mcp_details;
pub use mcp_details::lines as mcp_detail_lines;
mod mcp_summary;
pub use mcp_summary::lines as mcp_summary_lines;

#[cfg(test)]
mod tests;

/// Flatten line breaks before bounding a single presentation row in cells.
fn truncate(text: &str, width: usize) -> String {
    let flattened: String = text
        .chars()
        .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
        .collect();
    crate::cells::cut(&flattened, width)
}

/// Expand tabs and make controls visible before shared row wrapping.
fn visible(line: &str) -> String {
    let mut out = String::new();
    for ch in line.chars() {
        match ch {
            '\t' => out.push_str("    "),
            c if c.is_control() => out.push('\u{fffd}'),
            c => out.push(c),
        }
    }
    out
}
