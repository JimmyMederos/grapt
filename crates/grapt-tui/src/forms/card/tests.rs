//! The question card as a person uses it: the painted screen, the pointer and
//! the keys, through to the request that leaves the terminal.
use crate::forms::{Decision, Request};
use crate::{backend::Command, keys, mouse, ui::Ui};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use grapt_client::wire::{self, FormValue};
use ratatui::{backend::TestBackend, layout::Position, Terminal};
use serde_json::{json, Value};
use std::collections::BTreeMap;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const OTHER: &str = "Other (type custom answer)...";

struct Card {
    ui: Ui,
    backend: crate::backend::Backend,
    received: crate::Commands,
    _ready: std::sync::mpsc::Receiver<()>,
    terminal: Terminal<TestBackend>,
}

impl Card {
    fn new(fields: Value) -> Result<Self> {
        let form = json!({"data":{"id":"frm_card","sessionID":"ses_card","title":"Questions",
            "metadata":{"kind":"request_user_input"},"fields":fields}});
        let row = wire::decode_form(form.to_string().as_bytes())?;
        let mut ui = Ui::new(false);
        ui.input.composer.insert_str("KEPT DRAFT");
        let session = wire::session_id("ses_card")?;
        ui.forms.update(Some(session), None, vec![row]);
        let (backend, received, _ready) = crate::test_support::backend();
        let mut card = Self {
            ui,
            backend,
            received,
            _ready,
            terminal: Terminal::new(TestBackend::new(80, 30))?,
        };
        card.paint()?;
        Ok(card)
    }

    fn paint(&mut self) -> Result {
        self.terminal.draw(|frame| self.ui.draw(frame))?;
        Ok(())
    }

    /// Where `text` first appears on the painted screen.
    fn find(&self, text: &str) -> Option<Position> {
        let buffer = self.terminal.backend().buffer();
        buffer.area.positions().find(|at| {
            let rest: String = (at.x..buffer.area.right())
                .map(|x| buffer[(x, at.y)].symbol())
                .collect();
            rest.starts_with(text)
        })
    }

    fn shows(&self, text: &str) -> bool {
        self.find(text).is_some()
    }

    /// Press the middle of `text`, wherever the last paint put it.
    fn click(&mut self, text: &str) -> Result<Option<Request>> {
        let at = self.find(text).ok_or(format!("{text} is not shown"))?;
        mouse::handle(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: at.x + text.chars().count() as u16 / 2,
                row: at.y,
                modifiers: KeyModifiers::NONE,
            },
            &mut self.ui,
        );
        keys::modal::send_clicked(&mut self.ui, &self.backend);
        self.sent()
    }

    fn key(&mut self, code: KeyCode) -> Result<Option<Request>> {
        let key = KeyEvent::new(code, KeyModifiers::NONE);
        keys::handle_key(key, &mut self.ui, &self.backend)?;
        self.sent()
    }

    fn paste(&mut self, text: &str) -> Result {
        keys::paste(text, &mut self.ui);
        self.paint()
    }

    fn sent(&mut self) -> Result<Option<Request>> {
        self.paint()?;
        Ok(match self.received.try_recv() {
            Ok(Command::Form(request)) => Some(request),
            _ => None,
        })
    }
}

fn field(key: &str, kind: &str, options: &[&str]) -> Value {
    let options: Vec<_> = options
        .iter()
        .map(|label| json!({"value":label,"label":label,"description":format!("About {label}")}))
        .collect();
    json!({"key":key,"title":key,"description":format!("Which {key}?"),"type":kind,
        "required":true,"custom":true,"options":options})
}

/// The answer as the service decodes it from the request body.
fn answer(request: Option<Request>) -> Result<BTreeMap<String, FormValue>> {
    let Some(Decision::Answer(answer)) = request.ok_or("nothing was sent")?.decision else {
        return Err("the question was not answered".into());
    };
    Ok(wire::decode_form_reply(&wire::encode_form_reply(&answer)?)?)
}

fn one(key: &str, value: &str) -> (String, FormValue) {
    (key.into(), FormValue::Text(value.into()))
}

fn many(key: &str, values: &[&str]) -> (String, FormValue) {
    let values = values.iter().map(|value| (*value).into()).collect();
    (key.into(), FormValue::Texts(values))
}

#[test]
fn one_question_is_answered_by_clicks_alone_or_by_enter_alone() -> Result {
    let color = || json!([field("color", "string", &["Blue", "Red"])]);
    let mut card = Card::new(color())?;
    assert!(card.shows("Which color?") && card.shows("About Blue"));
    assert!(!card.shows("Next →"), "one question has nowhere to go");
    assert!(card.click("Red")?.is_none(), "choosing is not sending");
    let request = card.click("[ Submit ]")?;
    assert_eq!(answer(request)?, BTreeMap::from([one("color", "Red")]));

    let mut card = Card::new(color())?;
    card.key(KeyCode::Down)?;
    assert!(card.key(KeyCode::Enter)?.is_none());
    let request = card.key(KeyCode::Enter)?;
    assert_eq!(answer(request)?, BTreeMap::from([one("color", "Red")]));
    assert_eq!(keys::draft(&card.ui), "KEPT DRAFT");
    Ok(())
}

#[test]
fn choosing_leads_on_and_back_and_next_keep_every_answer() -> Result {
    let mut card = Card::new(json!([
        field("color", "string", &["Blue", "Red"]),
        field("size", "string", &["Small", "Large"]),
    ]))?;
    assert!(card.shows("Question 1 of 2 · 0 answered"));
    card.click("Blue")?;
    assert!(card.shows("Question 2 of 2 · 1 answered") && card.shows("Which size?"));
    assert!(!card.shows("Which color?"), "one question at a time");
    card.click("← Back")?;
    assert!(card.shows("Which color?") && card.shows("(•) Blue"));
    card.click("Red")?;
    assert!(card.shows("Which size?"));
    // Submitting early shows what is missing instead of sending half.
    card.click("← Back")?;
    assert!(card.click("[ Submit ]")?.is_none());
    assert!(card.shows("Which size?") && card.shows("still needs an answer"));
    card.click("← Back")?;
    card.click("Next →")?;
    card.key(KeyCode::Down)?;
    assert!(card.key(KeyCode::Enter)?.is_none());
    let request = card.key(KeyCode::Enter)?;
    let expected = BTreeMap::from([one("color", "Red"), one("size", "Large")]);
    assert_eq!(answer(request)?, expected);
    Ok(())
}

#[test]
fn other_opens_in_place_and_its_text_is_the_answer() -> Result {
    let fields = || {
        json!([
            field("color", "string", &["Blue", "Red"]),
            field("parts", "multiselect", &["Lid", "Box"]),
        ])
    };
    let mut card = Card::new(fields())?;
    card.click(OTHER)?;
    assert!(
        card.shows("Which color?") && card.shows("Red"),
        "still inline"
    );
    card.paste("Deep violet")?;
    card.key(KeyCode::Enter)?;
    assert!(card.shows("Which parts?"), "a written answer leads on too");
    card.click("Lid")?;
    card.click(OTHER)?;
    card.paste("Handle")?;
    // Submit takes the text still being typed.
    let request = card.click("[ Submit ]")?;
    let expected = BTreeMap::from([
        one("color", "Deep violet"),
        many("parts", &["Lid", "Handle"]),
    ]);
    assert_eq!(answer(request)?, expected);

    let mut card = Card::new(fields())?;
    card.click(OTHER)?;
    assert!(
        card.key(KeyCode::Esc)?.is_none(),
        "Esc leaves the text only"
    );
    assert!(card.ui.question_shown());
    Ok(())
}

#[test]
fn decline_is_one_click_or_one_escape() -> Result {
    let color = || json!([field("color", "string", &["Blue", "Red"])]);
    let clicked = Card::new(color())?.click("[ Decline ]")?;
    let pressed = Card::new(color())?.key(KeyCode::Esc)?;
    for request in [clicked, pressed] {
        assert_eq!(request.ok_or("decline")?.decision, Some(Decision::Cancel));
    }
    let card = Card::new(color())?;
    assert!(!card.shows("Ctrl+R") && card.shows("Esc decline"));
    Ok(())
}

/// Enter used to toggle the highlighted item off again on its way to the
/// answer, so two chosen items arrived as one.
#[test]
fn every_toggled_answer_is_sent_by_enter_and_by_submit() -> Result {
    let extras = || json!([field("extras", "multiselect", &["Fast", "Small", "Quiet"])]);
    let expected = BTreeMap::from([many("extras", &["Fast", "Small"])]);
    let mut card = Card::new(extras())?;
    card.key(KeyCode::Char(' '))?;
    card.key(KeyCode::Down)?;
    card.key(KeyCode::Char(' '))?;
    assert!(card.shows("[✓] Fast") && card.shows("[✓] Small") && card.shows("[ ] Quiet"));
    let request = card.key(KeyCode::Enter)?;
    assert_eq!(answer(request)?, expected);

    let mut card = Card::new(extras())?;
    for label in ["Fast", "Quiet", "Small", "Quiet"] {
        assert!(card.click(label)?.is_none());
    }
    let request = card.click("[ Submit ]")?;
    assert_eq!(answer(request)?, expected);
    Ok(())
}

/// The card is as tall as its question, and a long one on a short screen
/// still shows its buttons.
#[test]
fn the_card_fits_its_question_and_keeps_its_buttons_on_a_short_screen() -> Result {
    let mut card = Card::new(json!([field("color", "string", &["Blue", "Red"])]))?;
    let bottom = |card: &Card| card.find("[ Submit ]").map(|at| at.y);
    let top = card.find("Which color?").ok_or("question")?.y;
    assert!(bottom(&card).ok_or("buttons")? - top <= 8, "no empty space");
    for (width, height) in [(80, 16), (34, 20), (24, 14)] {
        card.terminal = Terminal::new(TestBackend::new(width, height))?;
        card.paint()?;
        assert!(card.shows("[ Submit ]"), "{width}x{height}");
        assert!(card.shows("Blue"), "{width}x{height}");
        assert!(card.click("[ Decline ]")?.is_some() || card.ui.forms.focused);
        card = Card::new(json!([field("color", "string", &["Blue", "Red"])]))?;
    }
    Ok(())
}
