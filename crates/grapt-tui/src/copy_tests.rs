//! Copying responses: the whole text whatever is on screen, and drags that
//! reach past the edge of the transcript.
use crate::clipboard::Action;
use crate::test_support::{slice, Result};
use crate::transcript::view::{last_reply_rows, Missing, Reply};
use crate::{mouse, ui::Ui};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use grapt_client::{wire, Bounds, SessionView, SliceKind};
use ratatui::{backend::TestBackend, layout::Position, Terminal};
use std::time::Duration;

const LEFT: MouseButton = MouseButton::Left;

fn paragraphs(count: usize) -> String {
    let rows: Vec<_> = (1..=count).map(|n| format!("Paragraph {n}.")).collect();
    rows.join("\n\n")
}

struct Chat {
    ui: Ui,
    terminal: Terminal<TestBackend>,
}

impl Chat {
    fn new(rows: Vec<grapt_client::SharedSlice>) -> Result<Self> {
        let mut ui = Ui::new(false);
        ui.transcript.update(true, 0, rows);
        let terminal = Terminal::new(TestBackend::new(60, 20))?;
        let mut chat = Self { ui, terminal };
        chat.paint()?;
        Ok(chat)
    }

    /// One frame as the terminal loop paints it.
    fn paint(&mut self) -> Result {
        assert!(self.ui.advance_history().is_none(), "asked for a page");
        self.terminal.draw(|frame| {
            self.ui.draw(frame);
            self.ui.selection.paint(
                frame.buffer_mut(),
                self.ui.layout.transcript_area,
                &self.ui.transcript,
                self.ui.palette,
            );
        })?;
        Ok(())
    }

    fn pointer(&mut self, kind: MouseEventKind, at: Position) {
        let event = MouseEvent {
            kind,
            column: at.x,
            row: at.y,
            modifiers: KeyModifiers::NONE,
        };
        mouse::handle(event, &mut self.ui);
        let canvas = self.terminal.backend().buffer();
        self.ui
            .selection
            .capture(canvas, self.ui.layout.transcript_area);
    }

    fn find(&self, text: &str) -> Option<Position> {
        let buffer = self.terminal.backend().buffer();
        buffer.area.positions().find(|at| {
            let rest: String = (at.x..buffer.area.right())
                .map(|x| buffer[(x, at.y)].symbol())
                .collect();
            rest.starts_with(text)
        })
    }

    /// Hold the button down for `steps` ticks of the loop's clock.
    fn hold(&mut self, steps: u64) -> Result {
        for step in 0..steps {
            mouse::tick(&mut self.ui, Duration::from_millis(1_000 + step * 50));
            self.paint()?;
        }
        Ok(())
    }

    fn marked(&self, at: Position) -> bool {
        self.terminal.backend().buffer()[at].bg == self.ui.palette.accent
    }
}

/// A finished reply of two texts, and the footer that ends it.
fn finished(texts: &[&str]) -> Result<Vec<grapt_client::SharedSlice>> {
    let items: Vec<_> = texts
        .iter()
        .map(|text| wire::MessageItem::Text((*text).into()))
        .collect();
    let finish = Some(wire::DurableFinish::Stop);
    let message = wire::assistant_message("msg_000000000001", &items, finish, Some((1, 2)), None)?;
    let page = wire::decode_messages(&wire::encode_messages(vec![message], None)?)?;
    let mut view = SessionView::new(&wire::session_id("ses_000000000001")?);
    view.apply_durable(&page.messages[0], Bounds::PRODUCTION)?;
    let mut rows = vec![slice(SliceKind::User, 0, "Write a lot", true)];
    rows.extend(view.slices);
    Ok(rows)
}

#[test]
fn one_click_copies_a_whole_response_longer_than_the_screen() -> Result {
    let long = paragraphs(80);
    let mut chat = Chat::new(finished(&[&long, "And the end."])?)?;
    assert!(chat.find("Paragraph 1.").is_none(), "it starts off screen");
    let chip = chat.find("[ Copy ]").ok_or("no copy button")?;
    let beside = Position::new(chip.x + 20, chip.y);
    for (at, copies) in [(beside, false), (chip, true)] {
        chat.pointer(MouseEventKind::Down(LEFT), at);
        chat.pointer(MouseEventKind::Up(LEFT), at);
        match chat.ui.clipboard.take_request() {
            Some(Action::CopyReply(reply)) if copies => {
                assert_eq!(reply.text, format!("{long}\n\nAnd the end."));
                assert_eq!(reply.missing, None);
            }
            None if !copies => {}
            _ => return Err(format!("copied {copies} at {at}").into()),
        }
    }
    Ok(())
}

#[test]
fn the_copy_command_takes_the_last_response_still_arriving() -> Result {
    let long = paragraphs(80);
    let mut chat = Chat::new(vec![
        slice(SliceKind::User, 0, "First", true),
        slice(SliceKind::Text, 1, "An old answer", true),
        slice(SliceKind::User, 2, "Second", true),
        slice(SliceKind::Text, 3, long.clone(), false),
    ])?;
    let (backend, _received, _ready) = crate::test_support::backend();
    crate::keys::paste("/copy", &mut chat.ui);
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    crate::keys::handle_key(enter, &mut chat.ui, &backend)?;
    let Some(Action::CopyReply(reply)) = chat.ui.clipboard.take_request() else {
        return Err("nothing was copied".into());
    };
    assert_eq!((reply.text, reply.missing), (long, None));
    Ok(())
}

#[test]
fn a_drag_held_above_the_transcript_scrolls_and_selects_what_it_passes() -> Result {
    let mut chat = Chat::new(vec![slice(SliceKind::Text, 0, paragraphs(80), true)])?;
    let start = chat.find("Paragraph 78.").ok_or("start")?;
    let end = Position::new(start.x + 12, start.y);
    chat.pointer(MouseEventKind::Down(LEFT), end);
    let above = Position::new(end.x, 0);
    chat.pointer(MouseEventKind::Drag(LEFT), above);
    chat.hold(20)?;
    assert!(chat.find("Paragraph 78.").is_none(), "it did not scroll");
    let area = chat.ui.layout.transcript_area;
    assert!(chat.marked(Position::new(end.x, area.y + 2)));
    // Coming back inside stops the scrolling and picks the end by hand.
    let target = chat.find("Paragraph 6").ok_or("target")?;
    let buffer = chat.terminal.backend().buffer();
    let first: String = (target.x..target.x + 13)
        .map(|x| buffer[(x, target.y)].symbol())
        .collect();
    chat.pointer(MouseEventKind::Drag(LEFT), target);
    chat.hold(5)?;
    assert_eq!(chat.find(&first), Some(target));
    chat.pointer(MouseEventKind::Up(LEFT), target);
    let Some(Action::Copy(text)) = chat.ui.clipboard.take_request() else {
        return Err("the drag copied nothing".into());
    };
    let rows: Vec<_> = text.lines().filter(|row| !row.is_empty()).collect();
    assert_eq!(rows.first().map(|row| row.trim()), Some(&*first));
    assert_eq!(rows.last().map(|row| row.trim()), Some("Paragraph 78."));
    let number: usize = first.trim_matches(|c: char| !c.is_ascii_digit()).parse()?;
    assert_eq!(rows.len(), 78 - number + 1, "a row was skipped");
    Ok(())
}

#[test]
fn a_drag_held_below_reaches_the_end_while_the_reply_is_saved() -> Result {
    let rows = || vec![slice(SliceKind::Text, 0, paragraphs(80), true)];
    let mut chat = Chat::new(rows())?;
    chat.ui.navigation.scroll(1_000);
    chat.paint()?;
    chat.paint()?;
    let start = chat.find("Paragraph 2.").ok_or("start")?;
    chat.pointer(MouseEventKind::Down(LEFT), start);
    let below = Position::new(start.x, 19);
    chat.pointer(MouseEventKind::Drag(LEFT), below);
    chat.hold(10)?;
    // The finished turn is read back in the middle of the drag.
    chat.ui.transcript.reconcile(rows());
    chat.hold(60)?;
    assert!(chat.find("Paragraph 80.").is_some(), "stopped early");
    chat.pointer(MouseEventKind::Up(LEFT), below);
    let Some(Action::Copy(text)) = chat.ui.clipboard.take_request() else {
        return Err("the drag copied nothing".into());
    };
    let rows = text.lines().filter(|row| !row.is_empty()).count();
    assert_eq!(rows, 79);
    // The wheel ends the selection, as it always has.
    let wheel = Position::new(start.x, start.y);
    chat.pointer(MouseEventKind::ScrollUp, wheel);
    assert!(chat.ui.selection.text().is_none());
    // A view opening over a held drag ends it.
    chat.pointer(MouseEventKind::Down(LEFT), start);
    chat.pointer(MouseEventKind::Drag(LEFT), Position::new(start.x, 0));
    chat.ui.modal = Some(crate::test_support::command(vec!["Result".into()]));
    mouse::tick(&mut chat.ui, Duration::from_secs(9));
    assert!(!chat.ui.selection.pressed() && mouse::ticking(&chat.ui).is_none());
    chat.ui.modal = None;
    Ok(())
}

/// While an older page is shown its own buttons copy its own replies, and
/// `/copy` still means the conversation's newest one.
#[test]
fn the_copy_command_takes_the_live_response_while_browsing() -> Result {
    let mut old = finished(&["An old answer"])?;
    old.truncate(3);
    let mut chat = Chat::new(old)?;
    let live = [
        slice(SliceKind::Text, 0, "Before", true),
        slice(SliceKind::User, 1, "Now", true),
        slice(SliceKind::Text, 2, "The newest", true),
        slice(SliceKind::Text, 3, "answer", false),
        slice(SliceKind::User, 4, "Queued next", true),
    ];
    let rows = last_reply_rows(&live);
    assert_eq!(rows.len(), 3, "only the prompt and its reply travel");
    let history = &mut chat.ui.session.edit().history;
    history.browsing = true;
    history.live_reply = rows.to_vec();
    let (backend, _received, _ready) = crate::test_support::backend();
    crate::actions::run(crate::actions::Action::CopyReply, &mut chat.ui, &backend)?;
    let Some(Action::CopyReply(reply)) = chat.ui.clipboard.take_request() else {
        return Err("nothing was copied".into());
    };
    assert_eq!(reply.text, "The newest\n\nanswer");
    assert_eq!(reply.missing, None);
    let chip = chat.find("[ Copy ]").ok_or("no copy button")?;
    chat.pointer(MouseEventKind::Down(LEFT), chip);
    chat.pointer(MouseEventKind::Up(LEFT), chip);
    let Some(Action::CopyReply(reply)) = chat.ui.clipboard.take_request() else {
        return Err("the button copied nothing".into());
    };
    assert_eq!(reply.text, "An old answer");
    Ok(())
}

#[test]
fn a_reply_cut_by_the_view_is_not_one_scrolling_completes() {
    let row = |cut| {
        let mut row = (*slice(SliceKind::Text, 1, "Part", true)).clone();
        row.truncated_bytes = cut;
        grapt_client::SharedSlice::from(row)
    };
    let missing = |rows: &[grapt_client::SharedSlice]| Reply::last_in(rows.iter())?.missing;
    let prompt = slice(SliceKind::User, 0, "Go", true);
    assert_eq!(missing(&[prompt.clone(), row(0)]), None);
    assert_eq!(missing(&[row(0)]), Some(Missing::Earlier));
    assert_eq!(missing(&[prompt, row(9)]), Some(Missing::Cut(9)));
    assert_eq!(missing(&[row(9)]), Some(Missing::Cut(9)));
}

/// Straight down from the last row ends in the cell it began in, and still
/// scrolls; at the end of the page the clock rests until there is more.
#[test]
fn a_straight_edge_drag_scrolls_then_rests_at_the_end_of_the_page() -> Result {
    let mut chat = Chat::new(vec![slice(SliceKind::Text, 0, paragraphs(80), true)])?;
    chat.ui.navigation.scroll(1_000);
    chat.paint()?;
    chat.paint()?;
    let area = chat.ui.layout.transcript_area;
    let first = chat.ui.transcript.row_at(area.y);
    let last = Position::new(area.x + 4, area.bottom() - 1);
    let below = Position::new(last.x, area.bottom());
    chat.pointer(MouseEventKind::Down(LEFT), last);
    chat.pointer(MouseEventKind::Drag(LEFT), below);
    assert!(mouse::ticking(&chat.ui).is_some());
    chat.hold(4)?;
    assert_ne!(
        chat.ui.transcript.row_at(area.y),
        first,
        "it did not scroll"
    );
    chat.hold(100)?;
    assert!(chat.find("Paragraph 80.").is_some());
    assert!(
        mouse::ticking(&chat.ui).is_none(),
        "ticking with no more text"
    );
    let more = slice(SliceKind::Text, 0, paragraphs(120), true);
    chat.ui.transcript.update(false, 0, vec![more]);
    while chat.ui.transcript.drain() {}
    assert!(
        mouse::ticking(&chat.ui).is_some(),
        "new text was not followed"
    );
    chat.hold(100)?;
    assert!(chat.find("Paragraph 120.").is_some());
    assert!(mouse::ticking(&chat.ui).is_none());
    chat.pointer(MouseEventKind::Drag(LEFT), Position::new(last.x, 0));
    assert!(
        mouse::ticking(&chat.ui).is_some(),
        "turning round was ignored"
    );
    // With no transcript left there is no edge to pull past.
    chat.ui.layout.transcript_area = ratatui::layout::Rect::default();
    assert!(mouse::ticking(&chat.ui).is_none());
    Ok(())
}
