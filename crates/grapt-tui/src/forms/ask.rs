//! The assistant's question card, in the composer's place: one question, its
//! options, and the buttons that answer it, as tall as they need.
use crate::forms::{card::Press, draft::Draft, editor, fields, unattended, Board};
use crate::transcript::{
    markdown::{literal, wrap},
    palette::Palette,
};
use grapt_client::{
    cells::{cells, cut},
    wire::{FormField, FormValue},
};
use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Padding},
    Frame,
};
use std::ops::Range;

/// The borders and one cell of padding on either side.
const FRAME: u16 = 4;
/// Rows of the question kept in view before the buttons give any up.
const LEAST_BODY: usize = 3;
/// Columns before an option's text: the pointer, its box and the gaps.
const INDENT: usize = 6;

/// A row of buttons, with the columns each one takes.
type ButtonRow = (Line<'static>, Vec<(Range<u16>, Press)>);

/// The question and its options, laid out for one width.
struct Body {
    rows: Vec<(Line<'static>, Option<Press>)>,
    /// The highlighted option's rows, or the row being typed on.
    focus: Range<usize>,
}

impl Board {
    /// The rows the card takes at `width`, at most `limit`.
    pub fn card_height(&self, width: u16, limit: u16) -> u16 {
        let Some((draft, field)) = self.shown() else {
            return 0;
        };
        let p = Palette::new(false);
        let width = width.saturating_sub(FRAME);
        let below = 2 + buttons(draft, width, p).len();
        let room = usize::from(limit).saturating_sub(2 + below);
        let rows = body(draft, field, width, p, room).rows.len() + below;
        u16::try_from(rows + 2).unwrap_or(u16::MAX).min(limit)
    }

    fn shown(&self) -> Option<(&Draft, &FormField)> {
        let draft = self.drafts.get(self.selected)?;
        Some((draft, draft.row.fields.get(draft.field)?))
    }

    pub fn draw_ask(&mut self, frame: &mut Frame<'_>, area: Rect, p: Palette) {
        self.hits.clear();
        frame.render_widget(Clear, area);
        let Some((draft, field)) = self.shown() else {
            return;
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(p.normal().fg(p.rule()))
            .style(p.normal())
            .padding(Padding::horizontal(1))
            .title(title(draft, field, area.width.saturating_sub(FRAME), p));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let height = usize::from(inner.height);
        let buttons = buttons(draft, inner.width, p);
        let hint = usize::from(height > buttons.len() + LEAST_BODY);
        let gap = usize::from(height > buttons.len() + hint + LEAST_BODY);
        let below = (buttons.len() + hint + gap).min(height.saturating_sub(1));
        let room = height - below;
        let body = body(draft, field, inner.width, p, room);
        let most = body.rows.len().saturating_sub(room);
        let top = if draft.follow {
            body.focus.end.saturating_sub(room).min(body.focus.start)
        } else {
            draft.scroll
        }
        .min(most);
        let mut hits = Vec::new();
        let row = |y: usize| Rect {
            y: inner.y + u16::try_from(y).unwrap_or(u16::MAX),
            height: 1,
            ..inner
        };
        for (y, (line, press)) in body.rows.into_iter().skip(top).take(room).enumerate() {
            frame.render_widget(line, row(y));
            hits.extend(press.map(|press| (row(y), press)));
        }
        for (y, (line, places)) in buttons.into_iter().take(below).enumerate() {
            let area = row(room + gap + y);
            if area.y >= inner.bottom() {
                break;
            }
            frame.render_widget(line, area);
            hits.extend(places.into_iter().map(|(columns, press)| {
                let button = Rect {
                    x: area.x + columns.start,
                    width: columns.end - columns.start,
                    ..area
                };
                (button, press)
            }));
        }
        if hint > 0 {
            frame.render_widget(self::hint(draft, field, inner.width, p), row(height - 1));
        }
        self.hits = hits;
        // Scrolling goes on from what is shown, not from past either end.
        if let Some(draft) = self.drafts.get_mut(self.selected) {
            draft.scroll = top;
        }
    }
}

/// The question's own short name, and how far along the questions are.
fn title(draft: &Draft, field: &FormField, width: u16, p: Palette) -> Line<'static> {
    let name = literal(field.title.as_deref().unwrap_or("Question")).replace('\n', " ");
    let (at, count) = draft.progress();
    let answered = draft
        .visible_fields()
        .iter()
        .filter_map(|index| draft.row.fields.get(*index))
        .filter(|field| draft.answered(field))
        .count();
    let step = if count > 1 {
        format!("Question {} of {count} · {answered} answered ", at + 1)
    } else {
        String::new()
    };
    let room = usize::from(width).saturating_sub(cells(&step) + 3);
    let mut spans = vec![Span::raw(" ")];
    let name = cut(&name, room).to_string();
    if !name.is_empty() {
        let bold = p.normal().add_modifier(Modifier::BOLD);
        spans.push(Span::styled(format!("{name} "), bold));
    }
    if !step.is_empty() {
        if spans.len() > 1 {
            spans.push(Span::styled("· ", p.normal().fg(p.faint())));
        }
        spans.push(Span::styled(step, p.normal().fg(p.muted)));
    }
    Line::from(spans)
}

/// Lay the question out. Every option shows its description when all of it
/// fits in `room`; otherwise only the highlighted one does.
fn body(draft: &Draft, field: &FormField, width: u16, p: Palette, room: usize) -> Body {
    let every = lay_out(draft, field, width, p, true);
    if every.rows.len() <= room {
        every
    } else {
        lay_out(draft, field, width, p, false)
    }
}

fn lay_out(draft: &Draft, field: &FormField, width: u16, p: Palette, every: bool) -> Body {
    let question = field
        .attributes
        .get("description")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(&draft.row.title);
    let strong = p.normal().add_modifier(Modifier::BOLD);
    let mut rows: Vec<_> = wrapped(question, width, strong)
        .into_iter()
        .chain([Line::default()])
        .map(|line| (line, None))
        .collect();
    let mut focus = 0..0;
    let input = fields::input(field);
    if let Ok(fields::Input::Choice | fields::Input::Multi) = input {
        let cursor = draft.choices.get(&field.key).copied().unwrap_or(0);
        let values = draft.choice_values(field);
        let inner = width.saturating_sub(INDENT as u16);
        for (index, value) in values.iter().enumerate() {
            let on = index == cursor && !draft.custom_edit;
            let start = rows.len();
            let option = fields::options(field).get(index);
            let label = option
                .and_then(|option| option["label"].as_str())
                .unwrap_or(value);
            let chosen = match draft.values.get(&field.key) {
                Some(FormValue::Text(text)) => text == value,
                Some(FormValue::Texts(items)) => items.contains(value),
                _ => false,
            };
            let mark = match (matches!(input, Ok(fields::Input::Multi)), chosen) {
                (true, true) => "[✓]",
                (true, false) => "[ ]",
                (false, true) => "(•)",
                (false, false) => "( )",
            };
            let press = Some(Press::Option(index));
            let label = option_rows(mark, chosen, label, on, width, p);
            rows.extend(label.into_iter().map(|line| (line, press)));
            let detail = option
                .and_then(|option| option["description"].as_str())
                .filter(|detail| (every || on) && !detail.trim().is_empty());
            rows.extend(
                detail
                    .into_iter()
                    .flat_map(|detail| wrapped(detail, inner, p.normal().fg(p.muted)))
                    .map(|line| (indented(line), press)),
            );
            if on {
                focus = start..rows.len();
            }
        }
        if fields::custom(field) {
            let on = draft.custom_edit || cursor >= values.len();
            let start = rows.len();
            let other = "Other (type custom answer)...";
            let label = option_rows(" + ", false, other, on, width, p);
            rows.extend(label.into_iter().map(|line| (line, Some(Press::Other))));
            if draft.custom_edit {
                focus = typed(draft, inner, p, true, &mut rows);
            } else if on {
                focus = start..rows.len();
            }
        }
    } else if let Ok(fields::Input::Text | fields::Input::Number) = input {
        focus = typed(draft, width, p, false, &mut rows);
    } else {
        let shown = match (&input, draft.values.get(&field.key)) {
            (Err(error), _) => error.to_string(),
            (Ok(_), Some(FormValue::Flag(true))) => "Yes".into(),
            (Ok(_), Some(FormValue::Flag(false))) => "No".into(),
            (Ok(_), _) => "Space chooses yes or no".into(),
        };
        rows.push((Line::styled(shown, p.normal()), None));
    }
    Body { rows, focus }
}

/// Append the answer being typed; the row its cursor is on.
fn typed(
    draft: &Draft,
    width: u16,
    p: Palette,
    indent: bool,
    rows: &mut Vec<(Line<'static>, Option<Press>)>,
) -> Range<usize> {
    let (lines, cursor) = editor::rows(&draft.editor, width, p);
    let at = rows.len() + cursor;
    rows.extend(lines.into_iter().map(|line| {
        let line = if indent { indented(line) } else { line };
        (line, None)
    }));
    at..at + 1
}

/// An option's whole label, over as many rows as it needs: options may differ
/// only at their ends.
fn option_rows(
    mark: &str,
    chosen: bool,
    label: &str,
    on: bool,
    width: u16,
    p: Palette,
) -> Vec<Line<'static>> {
    let ground = if on { p.selection() } else { p.background };
    let style = |color| Style::default().fg(color).bg(ground);
    let mut text = style(p.text);
    if on {
        text = text.add_modifier(Modifier::BOLD);
    }
    let label = Line::styled(literal(label).replace('\n', " "), text);
    let mut rows = wrap(vec![label], width.saturating_sub(INDENT as u16).max(1));
    for (row, line) in rows.iter_mut().enumerate() {
        let used = INDENT + line.width();
        let lead = if row == 0 {
            vec![
                Span::styled(if on { "› " } else { "  " }, style(p.accent)),
                Span::styled(
                    format!("{mark} "),
                    style(if chosen { p.good } else { p.muted }),
                ),
            ]
        } else {
            vec![Span::styled(" ".repeat(INDENT), text)]
        };
        line.spans.splice(0..0, lead);
        line.spans.push(Span::styled(
            " ".repeat(usize::from(width).saturating_sub(used)),
            style(p.text),
        ));
    }
    rows
}

fn wrapped(text: &str, width: u16, style: Style) -> Vec<Line<'static>> {
    let lines = text
        .lines()
        .map(|line| Line::styled(literal(line).into_owned(), style))
        .collect();
    wrap(lines, width.max(1))
}

fn indented(mut line: Line<'static>) -> Line<'static> {
    line.spans.insert(0, Span::raw(" ".repeat(INDENT)));
    line
}

/// The buttons, over as many rows as `width` needs, each with the columns it
/// takes. A button with nothing to do keeps its place, so pressing twice in
/// one spot never reaches a different one.
fn buttons(draft: &Draft, width: u16, p: Palette) -> Vec<ButtonRow> {
    let (at, count) = draft.progress();
    let open = draft.editable();
    let settled = !draft.pending && draft.decision.is_some();
    let ready = draft.unanswered().is_none();
    let steps = [
        ("[ ← Back ]", Press::Back, open && at > 0),
        ("[ Next → ]", Press::Next, open && at + 1 < count),
    ];
    let later = unattended(&draft.row).then_some(("[ Later ]", Press::Later, true));
    let ends = [
        ("[ Submit ]", Press::Submit, open || settled),
        ("[ Decline ]", Press::Decline, open || settled),
    ];
    let mut rows: Vec<ButtonRow> = vec![Default::default()];
    let mut used = 0u16;
    for (label, press, live) in steps
        .into_iter()
        .filter(|_| count > 1)
        .chain(ends)
        .chain(later)
    {
        let size = cells(label) as u16;
        if used > 0 && used + 1 + size > width {
            rows.push(Default::default());
            used = 0;
        }
        let Some((line, places)) = rows.last_mut() else {
            break;
        };
        if used > 0 {
            line.spans.push(Span::styled(" ", p.normal()));
            used += 1;
        }
        let style = match (live, press) {
            (false, _) => p.normal().fg(p.faint()),
            (true, Press::Submit) if ready => p.normal().fg(p.accent).add_modifier(Modifier::BOLD),
            (true, _) => p.normal().fg(p.text),
        };
        line.spans.push(Span::styled(label, style));
        if live {
            places.push((used..(used + size).min(width), press));
        }
        used += size;
    }
    rows
}

/// What the keys do now, or what stands in the way of the answer.
fn hint(draft: &Draft, field: &FormField, width: u16, p: Palette) -> Line<'static> {
    let note = literal(&draft.note).replace('\n', " ");
    if draft.pending {
        let waiting = if draft.decision.is_some() {
            "Sending your answer…"
        } else {
            "Checking this question…"
        };
        return Line::styled(waiting, p.normal().fg(p.muted));
    }
    if !note.is_empty() {
        return Line::styled(
            cut(&note, usize::from(width)).to_string(),
            p.normal().fg(p.amber()),
        );
    }
    let (at, count) = draft.progress();
    let onward = if at + 1 < count { "next" } else { "submit" };
    let answered = draft.answered(field);
    let leave = if unattended(&draft.row) {
        "later"
    } else {
        "decline"
    };
    let hint = match (draft.custom_edit, fields::input(field)) {
        (true, _) => "Enter keep answer · Esc options".to_owned(),
        (false, Ok(fields::Input::Multi)) if answered => {
            format!("↑/↓ move · Space toggle · Enter {onward} · Esc {leave}")
        }
        (false, Ok(fields::Input::Multi)) => format!("↑/↓ move · Space toggle · Esc {leave}"),
        (false, Ok(fields::Input::Choice)) if answered => {
            format!("↑/↓ move · Enter {onward} · Esc {leave}")
        }
        (false, Ok(fields::Input::Choice)) => format!("↑/↓ move · Enter choose · Esc {leave}"),
        (false, _) => format!("Enter {onward} · Esc {leave}"),
    };
    Line::styled(
        cut(&hint, usize::from(width)).to_string(),
        p.normal().fg(p.muted),
    )
}

#[cfg(test)]
mod tests {
    use crate::forms::{Board, Decision, Reply};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use grapt_client::wire::FormState;
    #[test]
    fn assistant_question_escape_declines_and_settlement_releases_the_input_band(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut row = crate::forms::tests::row("frm_assistant")?;
        row.metadata
            .insert("kind".into(), serde_json::json!("request_user_input"));
        let session = grapt_client::wire::session_id("ses_forms")?;
        let mut board = Board::default();
        board.update(Some(session.clone()), None, vec![row.clone()]);
        assert!(board.input_band());
        let request = board
            .key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .ok_or("decline not sent")?;
        assert_eq!(request.decision, Some(Decision::Cancel));
        assert!(board.reply(Reply {
            target: request.target,
            form: row.id.clone(),
            state: Some(FormState::Cancelled),
            validation_refused: false,
            note: String::new(),
        }));
        assert!(!board.input_band());
        board.update(Some(session.clone()), None, Vec::new());
        assert_eq!(board.count(), 0);

        board.update(Some(session.clone()), None, vec![row.clone()]);
        board.update(Some(session.clone()), None, Vec::new());
        assert!(!board.focused, "a removed question has no live waiter");
        assert!(!board.input_band());
        assert_eq!(board.count(), 0);

        board.update(Some(session.clone()), None, vec![row.clone()]);
        let unconfirmed = board
            .key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .ok_or("unconfirmed decline not sent")?;
        board.update(Some(session.clone()), None, Vec::new());
        assert!(!board.focused);
        assert!(!board.input_band());
        assert_eq!(
            board.count(),
            1,
            "keep an uncertain decision for reconciliation"
        );
        board.reply(Reply {
            target: unconfirmed.target,
            form: row.id,
            state: Some(FormState::Cancelled),
            validation_refused: false,
            note: String::new(),
        });
        board.update(Some(session), None, Vec::new());
        assert_eq!(board.count(), 0);
        Ok(())
    }
}
