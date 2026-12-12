//! One tool heading row: a status dot, a verb in a fixed column so adjacent
//! rows line their arguments up, the argument, and a concise outcome flush
//! right when the row has room for it beside the argument.
use ratatui::{
    style::Style,
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

/// Cells the verb column takes, so `Read`, `Edit` and `Ran` line up.
const VERB_COLUMN: usize = 5;
/// At most this narrow, the verb column tightens by one cell.
const NARROW: usize = 48;
/// An outcome goes right only while a title or command keeps this many
/// cells; a path must stay whole. Otherwise the outcome is dropped first.
const ARGUMENT_FLOOR: usize = 16;

pub(super) struct ToolRow {
    pub dot: Span<'static>,
    pub verb: Span<'static>,
    pub argument: String,
    pub argument_style: Style,
    /// How an argument too long for its room is shortened.
    pub shorten: Shorten,
    /// Shown flush right when it fits, such as `+1 −1` or `24 passed`.
    pub outcome: Vec<Span<'static>>,
    /// A shorter outcome tried when `outcome` does not fit, such as the
    /// elapsed time alone.
    pub fallback: Vec<Span<'static>>,
    /// Always kept at the end, such as the disclosure glyph.
    pub trailer: Option<Span<'static>>,
}

#[derive(Clone, Copy)]
pub(super) enum Shorten {
    /// Keep the start: commands and titles.
    End,
    /// Keep the end: paths, whose file name matters most.
    Start,
}

impl ToolRow {
    pub(super) fn line(self, width: u16) -> Line<'static> {
        let width = usize::from(width);
        let column = if width <= NARROW {
            VERB_COLUMN - 1
        } else {
            VERB_COLUMN
        };
        let dot = self.dot.content.width();
        let verb = self.verb.content.width();
        let pad = column.saturating_sub(verb) + 1;
        let head = dot + verb + pad;
        if width < head + 1 {
            // Too narrow for a column: the dot and as much verb as fits.
            if width < dot + 1 {
                return Line::default();
            }
            let style = self.verb.style;
            let verb = shorten(&self.verb.content, width - dot, Shorten::End);
            return Line::from(vec![self.dot, Span::styled(verb, style)]);
        }
        let trailer = self
            .trailer
            .as_ref()
            .map_or(0, |span| span.content.width() + 1);
        let argument = self.argument.width();
        let room = width.saturating_sub(head + trailer);
        // The outcome sits two cells clear of the argument it follows.
        let needed = match self.shorten {
            Shorten::End => argument.min(ARGUMENT_FLOOR),
            Shorten::Start => argument,
        };
        let cells = |spans: &[Span<'static>]| -> usize {
            spans.iter().map(|span| span.content.width()).sum()
        };
        let fits = |spans: &[Span<'static>]| {
            let outcome = cells(spans);
            outcome > 0 && room >= outcome + 2 + needed
        };
        let chosen = if fits(&self.outcome) {
            self.outcome
        } else if fits(&self.fallback) {
            self.fallback
        } else {
            Vec::new()
        };
        let outcome = cells(&chosen);
        let keep_outcome = outcome > 0;
        let argument_room = if keep_outcome {
            room - outcome - 2
        } else {
            room
        };
        let shown = shorten(&self.argument, argument_room, self.shorten);
        let mut spans = vec![self.dot, self.verb];
        if !shown.is_empty() {
            spans.push(Span::styled(" ".repeat(pad), self.argument_style));
            spans.push(Span::styled(shown, self.argument_style));
        }
        let used: usize = spans.iter().map(|span| span.content.width()).sum();
        if keep_outcome {
            let gap = width.saturating_sub(used + outcome + trailer).max(2);
            spans.push(Span::raw(" ".repeat(gap)));
            spans.extend(chosen);
        }
        if let Some(trailer) = self.trailer {
            if used + trailer.content.width() < width || keep_outcome {
                spans.push(Span::raw(" "));
                spans.push(trailer);
            }
        }
        Line::from(spans)
    }
}

/// `text` within `room` cells, marked with `…` where it was cut.
pub(super) fn shorten(text: &str, room: usize, side: Shorten) -> String {
    if text.width() <= room {
        return text.to_owned();
    }
    if room == 0 {
        return String::new();
    }
    match side {
        Shorten::End => super::tool_groups::fit(text, u16::try_from(room).unwrap_or(u16::MAX)),
        Shorten::Start if room == 1 => "…".into(),
        Shorten::Start => format!("…{}", grapt_client::cells::tail(text, room - 1)),
    }
}

/// Split a title such as `Ran cargo test` into its verb and argument.
pub(super) fn split_verb(title: &str) -> (&str, &str) {
    title.split_once(' ').unwrap_or((title, ""))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Style;

    fn row(verb: &str, argument: &str, outcome: &str) -> ToolRow {
        ToolRow {
            dot: Span::raw("● "),
            verb: Span::raw(verb.to_owned()),
            argument: argument.into(),
            argument_style: Style::default(),
            shorten: Shorten::Start,
            outcome: if outcome.is_empty() {
                Vec::new()
            } else {
                vec![Span::raw(outcome.to_owned())]
            },
            fallback: Vec::new(),
            trailer: None,
        }
    }

    fn text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn arguments_align_and_outcomes_sit_flush_right_while_they_fit() {
        let rows: Vec<String> = [
            row("Read", "3 files", ""),
            row("Edit", "src/composer/paste_tests.rs", "+1 −1"),
            row("Ran", "cargo test composer", "24 passed"),
        ]
        .into_iter()
        .map(|row| text(&row.line(60)))
        .collect();
        let column = |line: &str, needle: &str| line.find(needle).map(|at| line[..at].width());
        assert_eq!(column(&rows[0], "3 files"), Some(8));
        assert_eq!(column(&rows[1], "src/"), Some(8));
        assert_eq!(column(&rows[2], "cargo"), Some(8));
        assert_eq!(rows[1].width(), 60, "{:?}", rows[1]);
        assert!(rows[1].ends_with("+1 −1"));
        assert_eq!(rows[2].width(), 60);
        assert!(rows[2].ends_with("24 passed"));
    }

    #[test]
    fn a_narrow_row_keeps_the_path_and_drops_the_outcome_first() {
        let path = "src/composer/paste_tests.rs";
        let fits = text(&row("Edit", path, "+12 −3").line(36));
        assert!(fits.contains(path), "{fits}");
        assert!(!fits.contains("+12"), "{fits}");
        assert!(fits.width() <= 36);
        let cut = text(&row("Edit", path, "+12 −3").line(22));
        assert!(
            cut.ends_with("…paste_tests.rs"),
            "the file name survives: {cut}"
        );
        assert!(cut.width() <= 22);
        for width in 0..12 {
            let line = text(&row("Edit", path, "+1").line(width));
            assert!(line.width() <= usize::from(width), "{width}: {line:?}");
        }
    }
}
