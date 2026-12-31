//! Questions the assistant goes on without: a row above the composer until the
//! user opens the card.
use super::*;

const ONE: &str = "1 question waiting — click or F6 to answer";
const TWO: &str = "2 questions waiting — click or F6 to answer";

fn asked(id: &str, key: &str) -> Result<wire::FormRow> {
    let metadata = json!({"kind":"request_user_input","delivery":"async"});
    form(
        id,
        &metadata,
        &json!([field(key, "string", &["Blue", "Red"])]),
    )
}

impl Card {
    /// The service now lists `rows` as the Session's open questions.
    fn listed(&mut self, rows: Vec<wire::FormRow>) -> Result {
        let session = wire::session_id("ses_card")?;
        self.ui.forms.update(Some(session), None, rows);
        self.paint()
    }

    fn press(&mut self, at: Position) -> Result<Option<Request>> {
        let kind = MouseEventKind::Down(MouseButton::Left);
        let modifiers = KeyModifiers::NONE;
        let (column, row) = (at.x, at.y);
        let event = MouseEvent {
            kind,
            column,
            row,
            modifiers,
        };
        mouse::handle(event, &mut self.ui);
        keys::modal::send_clicked(&mut self.ui, &self.backend);
        self.sent()
    }
}

#[test]
fn a_waiting_question_takes_neither_the_keys_nor_the_running_turn() -> Result {
    let mut card = Card::of(vec![asked("frm_one", "color")?])?;
    assert!(card.shows(ONE) && !card.shows("Which color?"));
    assert!(card.shows("KEPT DRAFT") && card.ui.display_running(true));
    let (row, composer) = (card.find(ONE), card.find("KEPT DRAFT"));
    assert!(row.map(|at| at.y) < composer.map(|at| at.y));
    // Another arrives in the middle of a word.
    card.key(KeyCode::Char('!'))?;
    card.listed(vec![asked("frm_one", "color")?, asked("frm_two", "size")?])?;
    card.key(KeyCode::Char('?'))?;
    assert!(card.shows(TWO));
    assert_eq!(keys::draft(&card.ui), "KEPT DRAFT!?");
    Ok(())
}

#[test]
fn a_click_or_the_shortcut_opens_it_and_later_keeps_the_answer_so_far() -> Result {
    for escape in [true, false] {
        let mut card = Card::of(vec![asked("frm_one", "color")?])?;
        if escape {
            card.key(KeyCode::F(6))?;
        } else {
            card.click(ONE)?;
        }
        assert!(card.shows("Which color?") && !card.shows(ONE));
        assert!(card.ui.display_running(true), "the turn still works");
        card.click("Red")?;
        let closed = if escape {
            card.key(KeyCode::Esc)?
        } else {
            card.click("[ Later ]")?
        };
        assert!(closed.is_none(), "later is no decision");
        assert!(card.shows(ONE) && !card.shows("Which color?"));
        assert_eq!(keys::draft(&card.ui), "KEPT DRAFT");
        card.key(KeyCode::F(6))?;
        assert!(card.shows("(•) Red"));
        if escape {
            let request = card.click("[ Submit ]")?;
            assert_eq!(answer(request)?, BTreeMap::from([one("color", "Red")]));
        } else {
            let request = card.click("[ Decline ]")?.ok_or("decline")?;
            assert_eq!(request.decision, Some(Decision::Cancel));
        }
    }
    Ok(())
}

/// Withdrawn, stopped or answered in another window: the service lists it no
/// more, and what the last frame painted for it means nothing.
#[test]
fn a_question_settled_elsewhere_leaves_no_row_no_card_and_no_hits() -> Result {
    let mut card = Card::of(vec![asked("frm_one", "color")?])?;
    let row = card.find(ONE).ok_or("row")?;
    card.listed(Vec::new())?;
    assert!(!card.shows("waiting — click"));
    assert!(card.press(row)?.is_none() && !card.ui.question_shown());

    let mut card = Card::of(vec![asked("frm_one", "color")?, asked("frm_two", "size")?])?;
    card.click(TWO)?;
    let submit = card.find("[ Submit ]").ok_or("submit")?;
    card.click("Red")?;
    card.listed(vec![asked("frm_two", "size")?])?;
    assert!(!card.shows("Which color?") && !card.shows("Which size?"));
    assert!(card.shows(ONE), "the other still waits");
    assert!(card.press(submit)?.is_none());
    card.key(KeyCode::Char('!'))?;
    assert_eq!(keys::draft(&card.ui), "KEPT DRAFT!");
    Ok(())
}

#[test]
fn a_question_that_holds_the_turn_still_opens_over_waiting_ones() -> Result {
    let mut card = Card::of(vec![asked("frm_one", "color")?])?;
    let held = json!({"kind":"request_user_input"});
    let held = form(
        "frm_held",
        &held,
        &json!([field("size", "string", &["Small"])]),
    )?;
    let id = held.id.clone();
    card.listed(vec![asked("frm_one", "color")?, held])?;
    assert!(card.shows("Which size?") && !card.shows("[ Later ]"));
    assert!(!card.ui.display_running(true));
    let request = card.key(KeyCode::Esc)?.ok_or("decline")?;
    assert_eq!(request.form.id, id);
    card.listed(vec![asked("frm_one", "color")?])?;
    assert!(card.shows(ONE) && !card.shows("Which color?"));
    Ok(())
}

/// The card of a waiting question is open when one that holds the turn comes:
/// closing the first shows the second, and neither loses what was answered.
#[test]
fn a_question_that_holds_the_turn_follows_an_open_card() -> Result {
    let held = || {
        let metadata = json!({"kind":"request_user_input"});
        let fields = json!([field("size", "string", &["Small"])]);
        form("frm_held", &metadata, &fields)
    };
    for escape in [true, false] {
        let mut card = Card::of(vec![asked("frm_one", "color")?])?;
        card.key(KeyCode::F(6))?;
        card.click("Red")?;
        card.listed(vec![asked("frm_one", "color")?, held()?])?;
        assert!(card.shows("Which color?"), "the open card was taken away");
        if escape {
            card.key(KeyCode::Esc)?;
        } else {
            card.click("[ Later ]")?;
        }
        assert!(card.shows("Which size?") && !card.shows("[ Later ]"));
        assert!(
            !card.ui.display_running(true),
            "the turn waits for this one"
        );
        let request = card.key(KeyCode::Esc)?.ok_or("decline")?;
        assert_eq!(request.form.id, held()?.id);
        card.listed(vec![asked("frm_one", "color")?])?;
        card.click(ONE)?;
        assert!(card.shows("(•) Red"), "the earlier answer was lost");
    }
    // Reopening prefers it too, whichever question was shown last.
    let mut card = Card::of(vec![asked("frm_one", "color")?, held()?])?;
    card.ui.forms.focused = false;
    card.ui.forms.selected = 0;
    card.paint()?;
    card.key(KeyCode::F(6))?;
    assert!(card.shows("Which size?") && !card.shows("Which color?"));
    Ok(())
}

/// A completion popup is painted over the row, so a press there is not for it.
#[test]
fn a_popup_over_the_row_takes_the_press() -> Result {
    for (draft, popup) in [("/rew", "/ commands"), ("@src", "File search")] {
        let mut card = Card::of(vec![asked("frm_one", "color")?])?;
        let row = card.find(ONE).ok_or("row")?;
        card.ui.input.composer = crate::editor::Editor::default();
        card.ui.input.composer.insert_str(draft);
        card.ui.input.sync_slash(true);
        let ui = &mut card.ui;
        ui.input.mentions.sync(&ui.input.composer, true);
        card.paint()?;
        assert!(
            card.shows(popup) && !card.shows(ONE),
            "{draft}: not covered"
        );
        card.press(row)?;
        assert!(!card.ui.question_shown(), "{draft}: the hidden row opened");
        assert_eq!(keys::draft(&card.ui), draft);
        card.key(KeyCode::Esc)?;
        assert!(card.shows(ONE));
        card.click(ONE)?;
        assert!(card.shows("Which color?"));
    }
    Ok(())
}
