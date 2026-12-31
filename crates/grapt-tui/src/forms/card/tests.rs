//! The question card as a person uses it: the painted screen, the pointer and
//! the keys, through to the request that leaves the terminal.
use crate::forms::{Decision, Request};
use crate::{backend::Command, keys, mouse, ui::Ui};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use grapt_client::wire::{self, FormValue};
use ratatui::{backend::TestBackend, layout::Position, Terminal};
use serde_json::{json, Value};
use std::collections::BTreeMap;

mod waiting;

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
        let metadata = json!({"kind":"request_user_input"});
        Self::of(vec![form("frm_card", &metadata, &fields)?])
    }

    fn of(rows: Vec<wire::FormRow>) -> Result<Self> {
        let mut ui = Ui::new(false);
        ui.input.composer.insert_str("KEPT DRAFT");
        let session = wire::session_id("ses_card")?;
        ui.forms.update(Some(session), None, rows);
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

fn form(id: &str, metadata: &Value, fields: &Value) -> Result<wire::FormRow> {
    let form = json!({"data":{"id":id,"sessionID":"ses_card","title":"Questions",
        "metadata":metadata,"fields":fields}});
    Ok(wire::decode_form(form.to_string().as_bytes())?)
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

/// A resize moves every button before the next frame paints it: a click in
/// between means nothing, not whatever used to be there.
#[test]
fn a_click_before_the_card_is_painted_again_sends_nothing() -> Result {
    let mut card = Card::new(json!([field("color", "string", &["Blue", "Red"])]))?;
    card.ui.forms.unpainted();
    assert!(card.click("[ Decline ]")?.is_none());
    // An approval over the card hides it, and hidden buttons take no click.
    let ask = grapt_client::PermissionAsk {
        session_id: wire::session_id("ses_card")?,
        request_id: wire::permission_id("per_card")?,
        title: "Approval".into(),
        subtitle: String::new(),
        live: true,
        allow_always: true,
        call: None,
        preview: None,
    };
    let at = card.find("[ Decline ]").ok_or("decline")?;
    card.ui.permissions.edit().permission = Some(ask);
    card.paint()?;
    card.ui.permissions.edit().permission = None;
    card.ui.forms.click(at);
    assert!(card.ui.forms.take_clicked().is_none());
    card.paint()?;
    assert!(card.click("[ Decline ]")?.is_some());
    Ok(())
}

#[test]
fn nothing_is_decided_while_the_question_is_being_read() -> Result {
    let mut card = Card::new(json!([field("color", "string", &["Blue", "Red"])]))?;
    card.click("Blue")?;
    let read = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
    keys::handle_key(read, &mut card.ui, &card.backend)?;
    let read = card.sent()?.ok_or("state read")?;
    assert!(read.decision.is_none() && card.shows("Checking this question"));
    for code in [KeyCode::Enter, KeyCode::Esc] {
        assert!(card.key(code)?.is_none());
    }
    for button in ["[ Submit ]", "[ Decline ]"] {
        if card.shows(button) {
            assert!(card.click(button)?.is_none());
        }
    }
    card.ui.forms.reply(crate::forms::Reply {
        target: read.target,
        form: read.form.id,
        state: Some(wire::FormState::Pending),
        validation_refused: false,
        note: String::new(),
    });
    card.paint()?;
    // The read found it open, and no key pressed meanwhile stands as an answer.
    card.click("Red")?;
    let request = card.click("[ Submit ]")?;
    assert_eq!(answer(request)?, BTreeMap::from([one("color", "Red")]));
    Ok(())
}

#[test]
fn options_alike_until_their_ends_are_told_apart_when_narrow() -> Result {
    let shared = "Rebuild the whole index from the archive and";
    let labels = [format!("{shared} keep it"), format!("{shared} drop it")];
    let options = [labels[0].as_str(), labels[1].as_str()];
    let mut card = Card::new(json!([field("index", "string", &options)]))?;
    card.terminal = Terminal::new(TestBackend::new(40, 30))?;
    card.paint()?;
    assert!(card.shows("keep it") && card.shows("drop it"));
    card.click("drop it")?;
    let request = card.click("[ Submit ]")?;
    assert_eq!(answer(request)?, BTreeMap::from([one("index", &labels[1])]));
    Ok(())
}

#[test]
fn an_answer_the_question_refuses_says_why_and_stays_open() -> Result {
    let mut color = field("color", "string", &["Blue", "Red"]);
    color["maxLength"] = json!(12);
    let mut parts = field("parts", "multiselect", &["Lid", "Box"]);
    parts["maxItems"] = json!(1);
    let mut card = Card::new(json!([color, parts]))?;
    card.click(OTHER)?;
    card.paste("much too long an answer")?;
    for press in ["enter", "[ Submit ]", "Next"] {
        let sent = match press {
            "enter" => card.key(KeyCode::Enter)?,
            button => card.click(button)?,
        };
        assert!(sent.is_none() && card.shows("Text is too long"), "{press}");
        assert!(card.shows("much too long an answer"), "{press}");
    }
    card.key(KeyCode::Esc)?;
    card.click("Red")?;
    card.click("Lid")?;
    card.click("Box")?;
    assert!(card.click("[ Submit ]")?.is_none());
    assert!(card.shows("Too many selections"));
    Ok(())
}

#[test]
fn a_question_with_a_default_keeps_the_card_s_own_hint() -> Result {
    let mut color = field("color", "string", &["Blue", "Red"]);
    color["default"] = json!("Red");
    let card = Card::new(json!([color]))?;
    assert!(card.shows("(•) Red") && card.shows("Enter submit"));
    assert!(!card.shows("Defaults filled") && !card.shows("Ctrl+S"));
    Ok(())
}
