//! F4 reads the recorded usage when it opens, off the render loop, and shows
//! what the read returned, what it could not see, or why it failed.
use super::report::{Reading, UsageHistory};
use super::Tab;
use crate::backend::Command;
use crate::ui::{ActiveModal, Ui};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{backend::TestBackend, Terminal};
use serde_json::json;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn draw(ui: &mut Ui) -> Result<String> {
    let mut terminal = Terminal::new(TestBackend::new(100, 40))?;
    terminal.draw(|frame| ui.draw(frame))?;
    Ok(crate::test_support::screen(&terminal))
}

fn press(ui: &mut Ui, backend: &crate::backend::Backend, code: KeyCode) -> Result {
    crate::keys::handle_key(KeyEvent::new(code, KeyModifiers::NONE), ui, backend)?;
    Ok(())
}

fn show(ui: &mut Ui, tab: Tab) {
    if let Some(ActiveModal::Usage(pane)) = &mut ui.modal {
        pane.tab = tab;
    }
}

/// The service's answer, through the client's own decode: a priced and an
/// unpriced model on Dec 1, a quiet Dec 2, and Dec 3 with output only.
fn answer() -> Result<grapt_client::wire::UsageDays> {
    let row = |model: &str, calls: u64, priced: u64, usd: f64| {
        json!({"model": model, "calls": calls, "priced": priced, "missingUsage": 0,
               "cacheRead": 600, "cacheWrite": 100, "otherInput": 300, "output": 40,
               "estimatedUsd": usd})
    };
    let body = json!({
        "from": "2025-06-06", "to": "2025-12-03", "sessions": 9, "unreadable": 2,
        "undated": 0, "truncated": false,
        "days": [
            {"date": "2025-12-01", "models": [row("p/alpha", 2, 2, 0.3), row("p/beta", 1, 0, 0.0)]},
            {"date": "2025-12-02", "models": []},
            {"date": "2025-12-03", "models": [row("p/alpha", 1, 1, 0.01)]},
        ],
    });
    Ok(grapt_client::wire::decode_usage_days(&serde_json::to_vec(
        &body,
    )?)?)
}

#[test]
fn opening_f4_reads_history_once_and_usage_and_stats_chart_it() -> Result {
    let (backend, commands, _) = crate::test_support::backend();
    let mut ui = Ui::new(false);
    assert!(
        !crate::ui_ops::usage::request_history(&mut ui, &backend),
        "closed hub reads"
    );
    press(&mut ui, &backend, KeyCode::F(4))?;
    assert!(crate::ui_ops::usage::request_history(&mut ui, &backend));
    assert!(matches!(commands.try_recv()?, Command::UsageDays));
    assert_eq!(ui.usage.reading, Reading::Pending);
    // While the read is out, it is not asked for again.
    assert!(!crate::ui_ops::usage::request_history(&mut ui, &backend));
    assert!(commands.try_recv().is_err());
    show(&mut ui, Tab::Usage);
    assert!(draw(&mut ui)?.contains("Reading usage history…"));

    ui.usage.edit().settle(UsageHistory::from_wire(&answer()?));
    assert_eq!(ui.usage.reading, Reading::Read);
    let usage = draw(&mut ui)?;
    // The newest day leads, the quiet day is no gap, and the gaps the read
    // could not see are said beside the days.
    assert!(usage.contains("Wed Dec 3 · 1 calls"), "{usage}");
    assert!(usage.contains("7-day total · 4 calls"), "{usage}");
    assert!(
        usage.contains("UTC days · 2 sessions could not be read"),
        "{usage}"
    );
    press(&mut ui, &backend, KeyCode::Up)?;
    assert!(draw(&mut ui)?.contains("Tue Dec 2"));
    press(&mut ui, &backend, KeyCode::Up)?;
    let busy = draw(&mut ui)?;
    assert!(busy.contains("Mon Dec 1 · 3 calls"), "{busy}");
    assert!(
        busy.contains("$0.3000 estimated · 2/3 calls priced"),
        "{busy}"
    );
    press(&mut ui, &backend, KeyCode::Char('r'))?;
    assert!(draw(&mut ui)?.contains("7d [30d]"));

    show(&mut ui, Tab::Stats);
    let stats = draw(&mut ui)?;
    for expected in ["Active days", "2 / 182", "p/alpha", "p/beta", "UTC days"] {
        assert!(stats.contains(expected), "{expected}: {stats}");
    }

    // Closed, the read's standing is forgotten; opened again, it reads afresh.
    press(&mut ui, &backend, KeyCode::Esc)?;
    assert!(!crate::ui_ops::usage::request_history(&mut ui, &backend));
    assert_eq!(ui.usage.reading, Reading::Idle);
    press(&mut ui, &backend, KeyCode::F(4))?;
    assert!(crate::ui_ops::usage::request_history(&mut ui, &backend));
    assert!(matches!(commands.try_recv()?, Command::UsageDays));
    Ok(())
}

#[test]
fn a_failed_read_says_why_and_leaves_no_stale_days() -> Result {
    let (backend, _commands, _) = crate::test_support::backend();
    let mut ui = Ui::new(false);
    press(&mut ui, &backend, KeyCode::F(4))?;
    crate::ui_ops::usage::request_history(&mut ui, &backend);
    ui.usage.edit().settle(UsageHistory::from_wire(&answer()?));
    ui.usage
        .edit()
        .settle(Err(super::report::UsageReadError::Refused(
            "HTTP 404: route not found".into(),
        )));
    assert!(ui.usage.history.is_none());
    for tab in [Tab::Usage, Tab::Stats] {
        show(&mut ui, tab);
        let text = draw(&mut ui)?;
        assert!(
            text.contains("Usage history unavailable: HTTP 404: route not found"),
            "{text}"
        );
        assert!(
            !text.contains("Dec 1") && !text.contains("$0.00 "),
            "{text}"
        );
    }
    Ok(())
}

#[test]
fn an_answer_with_an_unreadable_day_is_refused_whole() -> Result {
    let mut days = answer()?;
    days.days[1].date = "2025-02-30".into();
    let refused = UsageHistory::from_wire(&days);
    assert!(
        refused
            .as_ref()
            .is_err_and(|reason| reason.to_string().contains("2025-02-30")),
        "{refused:?}"
    );
    let empty = grapt_client::wire::UsageDays {
        days: Vec::new(),
        ..answer()?
    };
    let mut ui = Ui::new(false);
    ui.modal = Some(ActiveModal::Usage(super::Pane::at(Tab::Usage)));
    ui.usage.edit().settle(UsageHistory::from_wire(&empty));
    assert!(draw(&mut ui)?.contains("No multi-day usage history on this device yet."));
    Ok(())
}
