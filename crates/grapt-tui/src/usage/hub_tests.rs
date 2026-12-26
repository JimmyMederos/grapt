//! F4's tabs against replies decoded from the public wire, as a session
//! shows them: totals reconcile, unknowns stay unknown, keys reach every tab.
use super::report::{self, Day, ModelDay, Reply, UsageHistory};
use super::{Pane, Tab};
use crate::ui::{ActiveModal, Ui};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use grapt_client::{wire, Bounds, SessionView, SharedSlice, SliceKind};
use ratatui::{backend::TestBackend, Terminal};
use serde_json::{json, Value};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Noon UTC on a fixed day, so every local time zone keeps the same date.
const NOON: u64 = 1_765_540_800_000;
const DAY: u64 = 86_400_000;

struct Recorded {
    model: &'static str,
    /// `(input, cache read, output)`; `None` reports no usage at all.
    usage: Option<(u64, u64, u64)>,
    usd: Option<f64>,
    day: u64,
}

fn assistant(index: usize, reply: &Recorded) -> Result<grapt_api::wire::SessionMessageInfoDto> {
    let dto = wire::assistant_message(
        &format!("msg_{index:012}"),
        &[],
        Some(wire::DurableFinish::Stop),
        None,
        None,
    )?;
    let mut value = serde_json::to_value(dto)?;
    let at = NOON + reply.day * DAY + index as u64;
    value["time"] = json!({"created": at, "completed": at});
    value["model"]["id"] = reply.model.into();
    if let Some((input, read, output)) = reply.usage {
        value["observedUsage"] = json!({"inputTotal": input, "cacheRead": read, "output": output});
    }
    value["metadata"] = match reply.usd {
        Some(usd) => json!({"estimatedCost": {"status": "estimated", "usd": usd,
            "policy": "pinned", "scope": "assistant-message-api-equivalent"}}),
        None => json!({"estimatedCost": {"status": "unavailable", "reason": "unpriced model"}}),
    };
    Ok(grapt_api::wire::SessionMessageInfoDto::Assistant(Box::new(
        serde_json::from_value::<Value>(value).and_then(serde_json::from_value)?,
    )))
}

/// The replies as a session's slices, with a finished compaction before
/// the reply at `compacted_before`.
fn history(replies: &[Recorded], compacted_before: Option<usize>) -> Result<Vec<SharedSlice>> {
    compacted(replies, compacted_before.as_slice())
}

/// The replies as a session's slices, with a finished compaction before
/// each reply listed in `before`.
fn compacted(replies: &[Recorded], before: &[usize]) -> Result<Vec<SharedSlice>> {
    let rows = replies
        .iter()
        .enumerate()
        .map(|(index, reply)| assistant(index + 1, reply))
        .collect::<Result<Vec<_>>>()?;
    let page = wire::decode_messages(&wire::encode_messages(rows, None)?)?;
    let mut view = SessionView::new(&wire::session_id("ses_000000000001")?);
    for message in &page.messages {
        view.apply_durable(message, Bounds::PRODUCTION)?;
    }
    let mut slices = Vec::new();
    let mut seen = 0;
    for slice in view.slices {
        if slice.footer.is_some() {
            seen += 1;
            if before.contains(&(seen - 1)) {
                let mut marker =
                    crate::test_support::slice(SliceKind::System, 900 + seen, "", true);
                marker.compaction = Some(Box::new(wire::Compaction {
                    id: wire::MessageWireId::parse(format!("msg_{:012}", 900 + seen))
                        .ok_or("id")?,
                    phase: wire::CompactionPhase::Completed,
                }));
                slices.push(marker);
            }
        }
        slices.push(slice);
    }
    Ok(slices)
}

/// Mixed models, a priced and an unpriced reply, a measured zero, a reply
/// without usage, and a reply with no input.
fn mixed() -> Vec<Recorded> {
    vec![
        Recorded {
            model: "model-a",
            usage: Some((1000, 900, 50)),
            usd: Some(0.01),
            day: 0,
        },
        Recorded {
            model: "model-b",
            usage: Some((200, 0, 10)),
            usd: None,
            day: 0,
        },
        Recorded {
            model: "model-a",
            usage: None,
            usd: None,
            day: 2,
        },
        Recorded {
            model: "model-b",
            usage: Some((0, 0, 5)),
            usd: Some(0.002),
            day: 2,
        },
    ]
}

fn draw(ui: &mut Ui, width: u16, height: u16) -> Result<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height))?;
    terminal.draw(|frame| ui.draw(frame))?;
    Ok(crate::test_support::screen(&terminal))
}

fn press(ui: &mut Ui, backend: &crate::backend::Backend, code: KeyCode) -> Result {
    crate::keys::handle_key(KeyEvent::new(code, KeyModifiers::NONE), ui, backend)?;
    Ok(())
}

fn tab(ui: &Ui) -> Option<Tab> {
    match &ui.modal {
        Some(ActiveModal::Usage(pane)) => Some(pane.tab),
        _ => None,
    }
}

/// A typed history: day 0 mixes models, a priced and an unpriced call and
/// calls without usage; day 1 is quiet; day 2 has no records; day 3 has
/// only output.
fn recorded_history() -> Result<UsageHistory> {
    let day = |n: u64| {
        chrono::NaiveDate::from_ymd_opt(2025, 12, 1)
            .and_then(|first| first.checked_add_days(chrono::Days::new(n)))
            .ok_or("date")
    };
    let row =
        |model: &str, calls, priced, missing_usage, read, write, other, output, usd| ModelDay {
            model: model.into(),
            calls,
            priced,
            missing_usage,
            cache_read: read,
            cache_write: write,
            other_input: other,
            output,
            estimated_usd: usd,
        };
    let mut days = std::collections::BTreeMap::new();
    days.insert(
        day(0)?,
        vec![
            row("p1/model-a", 3, 2, 1, 900, Some(50), 100, 40, 0.03),
            row("p1/model-b", 1, 0, 0, 0, None, 200, 10, 0.0),
        ],
    );
    days.insert(day(1)?, Vec::new());
    days.insert(
        day(3)?,
        vec![row("p1/model-a", 2, 2, 0, 0, None, 0, 5, 0.002)],
    );
    Ok(UsageHistory {
        days,
        ..UsageHistory::default()
    })
}

#[test]
fn session_totals_count_each_reply_once_and_unknowns_stay_unknown() -> Result {
    let mut transcript = crate::transcript::view::Transcript::new();
    transcript.update(true, 0, history(&mixed(), None)?);
    let replies: Vec<Reply<'_>> = transcript
        .replies()
        .into_iter()
        .map(|(after_compaction, footer)| Reply {
            after_compaction,
            footer,
        })
        .collect();
    let mut total = report::total(&replies);
    // Decoding refuses more reads than input; a footer that still carried
    // it is counted apart and left out of the share.
    let mut odd = replies[0].footer.clone();
    (odd.input, odd.cache_read, odd.output, odd.estimated_usd) =
        (Some(10), Some(11), Some(1), None);
    total.add(&odd);
    assert_eq!((total.replies, total.input, total.output), (5, 1210, 66));
    assert_eq!(
        (total.measured, total.no_input, total.inconsistent),
        (2, 1, 1)
    );
    assert_eq!(total.reported, 4, "the reply without usage is not reported");
    // A measured zero counts toward the share; no input and no report do not.
    assert_eq!(
        total.share(),
        crate::transcript::turn_footer::CacheShare::Measured {
            read: 900,
            input: 1200
        }
    );
    assert_eq!(total.cost(), "$0.0120 estimated · 2/5 replies priced");
    let none = report::Totals {
        replies: 2,
        ..Default::default()
    };
    assert_eq!(
        none.cost(),
        "Cost unavailable",
        "nothing priced is not zero"
    );
    Ok(())
}

#[test]
fn history_days_and_models_reconcile_and_quiet_days_differ_from_missing_ones() -> Result {
    let history = recorded_history()?;
    let span = history.range(7);
    let kinds: Vec<&str> = span
        .iter()
        .map(|(_, day)| match day {
            Day::Recorded(_) => "recorded",
            Day::Quiet => "quiet",
            Day::NoRecords => "none",
        })
        .collect();
    assert_eq!(
        kinds,
        ["none", "none", "none", "recorded", "quiet", "none", "recorded"]
    );
    let days = report::sum(&span);
    let mut models = report::Calls::default();
    for (_, model) in history.models(7) {
        models.calls += model.calls;
        models.priced += model.priced;
        models.missing_usage += model.missing_usage;
        models.cache_read += model.cache_read;
        models.cache_write += model.cache_write;
        models.other_input += model.other_input;
        models.output += model.output;
        models.usd += model.usd;
    }
    assert!((days.usd - models.usd).abs() < 1e-12);
    models.usd = days.usd;
    assert_eq!(days, models, "day and model totals reconcile");
    assert_eq!((days.calls, days.priced, days.missing_usage), (6, 4, 1));
    assert_eq!(days.input(), 1250, "reads, writes and other input");
    assert_eq!(days.cost(), "$0.0320 estimated · 4/6 calls priced");
    let unpriced = history.models(7).get("p1/model-b").map(report::Calls::cost);
    assert_eq!(unpriced.as_deref(), Some("Cost unavailable"));
    assert_eq!(
        days.share(),
        crate::transcript::turn_footer::CacheShare::Measured {
            read: 900,
            input: 1250
        }
    );
    Ok(())
}

#[test]
fn usage_tab_is_honest_without_history_and_charts_it_when_present() -> Result {
    let (backend, _commands, _) = crate::test_support::backend();
    let mut ui = Ui::new(false);
    ui.transcript.update(true, 0, history(&mixed(), None)?);
    ui.modal = Some(ActiveModal::Usage(Pane::at(Tab::Usage)));
    let text = draw(&mut ui, 110, 44)?;
    assert!(
        text.contains("No multi-day usage history on this device yet."),
        "{text}"
    );
    assert!(
        text.contains("$0.0120 estimated · 2/4 replies priced"),
        "{text}"
    );
    assert!(text.contains("3/4 replies reported usage"), "{text}");
    assert!(
        text.contains("leaves out separate compaction calls and retries"),
        "{text}"
    );
    assert_no_invented_spend(&text);

    ui.usage.edit().history = Some(recorded_history()?);
    let text = draw(&mut ui, 110, 44)?;
    assert!(
        text.contains("› Thu Dec 4 · 2 calls"),
        "the newest day leads: {text}"
    );
    assert!(text.contains("7-day total · 6 calls"), "{text}");
    assert!(
        text.contains("$0.0320 estimated · 4/6 calls priced"),
        "{text}"
    );
    for (presses, shown) in [(1, "› Wed Dec 3"), (1, "› Tue Dec 2")] {
        for _ in 0..presses {
            press(&mut ui, &backend, KeyCode::Up)?;
        }
        let text = draw(&mut ui, 110, 44)?;
        assert!(text.contains(shown), "{shown}: {text}");
        let expected = if shown.contains("Dec 3") {
            "No records"
        } else {
            "0 calls"
        };
        assert!(text.contains(expected), "{shown}: {text}");
    }
    press(&mut ui, &backend, KeyCode::Up)?;
    let text = draw(&mut ui, 110, 44)?;
    assert!(text.contains("› Mon Dec 1 · 4 calls"), "{text}");
    assert!(
        text.contains("$0.0300 estimated · 2/4 calls priced"),
        "{text}"
    );
    assert!(text.contains("incl. 50 cache writes"), "{text}");
    assert!(text.contains("1/4 calls reported no usage"), "{text}");
    // The 30-day range keeps the chosen day.
    press(&mut ui, &backend, KeyCode::Char('r'))?;
    let text = draw(&mut ui, 110, 44)?;
    assert!(
        text.contains("7d [30d]") && text.contains("› Mon Dec 1"),
        "{text}"
    );
    assert!(text.contains("30-day total · 6 calls"), "{text}");
    assert_no_invented_spend(&text);
    Ok(())
}

fn assert_no_invented_spend(text: &str) {
    // `$0.0020` is a real amount; a bare `$0.00` would be unknown shown as zero.
    let zero = text
        .match_indices("$0.00")
        .any(|(at, found)| !text[at + found.len()..].starts_with(|ch: char| ch.is_ascii_digit()));
    assert!(!zero, "unknown spend shown as zero: {text}");
    for forbidden in [
        "plan",
        "Plan",
        "quota",
        "Quota",
        "limit",
        "reset",
        "subscription",
    ] {
        assert!(!text.contains(forbidden), "{forbidden}: {text}");
    }
}

#[test]
fn every_tab_is_reachable_by_key_and_closing_keeps_the_draft_and_scroll() -> Result {
    let (backend, _commands, _) = crate::test_support::backend();
    let mut ui = Ui::new(false);
    ui.transcript.update(true, 0, history(&mixed(), Some(2))?);
    ui.input.composer.insert_str("keep this draft");
    draw(&mut ui, 100, 30)?;
    let scrolled = ui.transcript.scrolled();
    press(&mut ui, &backend, KeyCode::F(4))?;
    assert_eq!(tab(&ui), Some(Tab::Status));
    for expected in [Tab::Usage, Tab::Cache, Tab::Stats, Tab::Config, Tab::Status] {
        // Config keeps its arrows for changing a value; Tab leaves it.
        let next = if tab(&ui) == Some(Tab::Config) {
            KeyCode::Tab
        } else {
            KeyCode::Right
        };
        press(&mut ui, &backend, next)?;
        assert_eq!(tab(&ui), Some(expected));
        let text = draw(&mut ui, 100, 30)?;
        assert!(text.contains(expected.title()), "{text}");
    }
    press(&mut ui, &backend, KeyCode::Left)?;
    assert_eq!(tab(&ui), Some(Tab::Config));
    press(&mut ui, &backend, KeyCode::Tab)?;
    assert_eq!(tab(&ui), Some(Tab::Status));
    press(&mut ui, &backend, KeyCode::Char('4'))?;
    assert_eq!(tab(&ui), Some(Tab::Stats));
    press(&mut ui, &backend, KeyCode::Char('2'))?;
    assert_eq!(tab(&ui), Some(Tab::Usage));
    // Small and empty windows draw without panicking.
    for (width, height) in [(30, 7), (12, 4), (0, 0), (100, 30)] {
        draw(&mut ui, width, height)?;
    }
    for close in [KeyCode::Esc, KeyCode::F(4)] {
        press(&mut ui, &backend, KeyCode::F(4))?;
        if tab(&ui).is_none() {
            press(&mut ui, &backend, KeyCode::F(4))?;
        }
        press(&mut ui, &backend, close)?;
        assert!(ui.modal.is_none(), "{close:?} did not close F4");
        assert_eq!(crate::ui::draft(&ui), "keep this draft");
        assert_eq!(ui.transcript.scrolled(), scrolled);
    }
    Ok(())
}

#[test]
fn cache_jumps_past_a_compaction_and_stats_keep_the_day_across_input_and_output() -> Result {
    let (backend, _commands, _) = crate::test_support::backend();
    let mut ui = Ui::new(false);
    ui.transcript.update(true, 0, history(&mixed(), Some(2))?);
    ui.modal = Some(ActiveModal::Usage(Pane::at(Tab::Cache)));
    let text = draw(&mut ui, 100, 40)?;
    assert!(text.contains("Request 4 · latest"), "{text}");
    assert!(text.contains("◆"), "the compaction is marked: {text}");
    press(&mut ui, &backend, KeyCode::Char('c'))?;
    let text = draw(&mut ui, 100, 40)?;
    assert!(
        text.contains("Request 3 · resumed after compaction"),
        "{text}"
    );
    assert!(
        text.contains("Cache reads  not reported for this reply"),
        "{text}"
    );
    assert!(text.contains("A kept prefix alone does"), "{text}");
    press(&mut ui, &backend, KeyCode::Up)?;
    let text = draw(&mut ui, 100, 40)?;
    assert!(
        text.contains("Request 2") && text.contains("0 of 200 input tokens"),
        "{text}"
    );

    let text = {
        press(&mut ui, &backend, KeyCode::Right)?;
        draw(&mut ui, 100, 40)?
    };
    assert_eq!(tab(&ui), Some(Tab::Stats));
    assert!(
        text.contains("No multi-day usage history on this device yet."),
        "{text}"
    );
    ui.usage.edit().history = Some(recorded_history()?);
    press(&mut ui, &backend, KeyCode::Up)?;
    press(&mut ui, &backend, KeyCode::Up)?;
    let selected = |text: &str| {
        text.lines()
            .find(|line| line.contains("› "))
            .and_then(|line| line.split("› ").nth(1))
            .map(|rest| {
                rest.split(" · ")
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_owned()
            })
    };
    let input = draw(&mut ui, 100, 40)?;
    let date = selected(&input).ok_or("no selected day")?;
    assert!(input.contains("[Input] Output"), "{input}");
    press(&mut ui, &backend, KeyCode::Char('o'))?;
    let output = draw(&mut ui, 100, 40)?;
    assert!(output.contains("Input [Output]"), "{output}");
    assert_eq!(
        selected(&output),
        Some(date.clone()),
        "the day stays chosen"
    );
    press(&mut ui, &backend, KeyCode::Char('i'))?;
    assert_eq!(selected(&draw(&mut ui, 100, 40)?), Some(date));
    assert!(
        output.contains("p1/model-a") && output.contains("p1/model-b"),
        "{output}"
    );
    Ok(())
}

#[test]
fn config_searches_and_saves_real_preferences_and_named_tabs_open_directly() -> Result {
    let profile = crate::test_support::Profile::new()?;
    let (backend, _commands, _) = crate::test_support::backend();
    let mut ui = Ui::new(false);
    ui.preferences = crate::settings::Preferences::load(&profile.0)?;
    let before = ui.preferences.values.copy_on_select;
    for (slash, expected) in [
        ("/usage", Tab::Usage),
        ("/cache", Tab::Cache),
        ("/stats", Tab::Stats),
        ("/config", Tab::Config),
    ] {
        let action = crate::action_spec::slash(slash).ok_or(slash)?;
        crate::actions::run(action, &mut ui, &backend)?;
        assert_eq!(tab(&ui), Some(expected), "{slash}");
    }
    // F4 and `/status` keep their meaning; F7 still chooses an agent.
    assert_eq!(
        crate::action_spec::key(KeyEvent::new(KeyCode::F(4), KeyModifiers::NONE)),
        Some(crate::action_spec::Action::Usage)
    );
    assert_eq!(crate::action_spec::slash("/status"), None);
    assert_eq!(
        crate::action_spec::key(KeyEvent::new(KeyCode::F(7), KeyModifiers::NONE)),
        Some(crate::action_spec::Action::Agents)
    );

    for ch in "copy".chars() {
        press(&mut ui, &backend, KeyCode::Char(ch))?;
    }
    let text = draw(&mut ui, 100, 30)?;
    assert!(
        text.contains("Copy on selection") && !text.contains("Color mode"),
        "{text}"
    );
    press(&mut ui, &backend, KeyCode::Enter)?;
    assert_eq!(
        crate::settings::Preferences::load(&profile.0)?
            .values
            .copy_on_select,
        !before
    );
    assert!(draw(&mut ui, 100, 30)?.contains("Copy on selection saved"));
    // As in /settings, the arrows change the value and leave the tab alone.
    for (key, value) in [(KeyCode::Left, before), (KeyCode::Right, !before)] {
        press(&mut ui, &backend, key)?;
        assert_eq!(tab(&ui), Some(Tab::Config));
        let saved = crate::settings::Preferences::load(&profile.0)?.values;
        assert_eq!(saved.copy_on_select, value, "{key:?}");
    }
    // Esc clears the search first, then closes.
    press(&mut ui, &backend, KeyCode::Esc)?;
    assert_eq!(tab(&ui), Some(Tab::Config));
    assert!(draw(&mut ui, 100, 30)?.contains("Color mode"));
    press(&mut ui, &backend, KeyCode::Esc)?;
    assert!(ui.modal.is_none());
    Ok(())
}

#[test]
fn c_and_shift_c_step_through_every_compaction_and_a_gone_reply_is_named() -> Result {
    let (backend, _commands, _) = crate::test_support::backend();
    let mut ui = Ui::new(false);
    let mut replies = mixed();
    replies.extend(mixed().into_iter().take(2));
    ui.transcript.update(true, 0, compacted(&replies, &[1, 4])?);
    ui.modal = Some(ActiveModal::Usage(Pane::at(Tab::Cache)));
    let request = |ui: &mut Ui| -> Result<String> {
        let text = draw(ui, 100, 40)?;
        Ok(text
            .lines()
            .find_map(|line| line.split_once("Request ").map(|(_, rest)| rest))
            .map(|rest| {
                rest.split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_owned()
            })
            .unwrap_or_default())
    };
    assert_eq!(request(&mut ui)?, "6");
    // `c` goes to the next request after a compaction, wrapping; `C` to the
    // previous one, wrapping the other way.
    for (key, expected) in [('c', "2"), ('c', "5"), ('c', "2"), ('C', "5"), ('C', "2")] {
        press(&mut ui, &backend, KeyCode::Char(key))?;
        assert_eq!(request(&mut ui)?, expected, "{key}");
    }

    // A pinned reply that is no longer loaded is said to be gone, and no
    // other request's details stand in under it.
    if let Some(ActiveModal::Usage(pane)) = &mut ui.modal {
        pane.reply = Some(wire::MessageWireId::parse("msg_000000000777".into()).ok_or("id")?);
    }
    let text = draw(&mut ui, 100, 40)?;
    assert!(text.contains("That reply is no longer loaded"), "{text}");
    assert!(!text.contains("Request "), "{text}");
    press(&mut ui, &backend, KeyCode::Char('c'))?;
    assert_eq!(request(&mut ui)?, "2");
    Ok(())
}

#[test]
fn a_measured_zero_share_sits_below_any_cache_read() -> Result {
    let mut ui = Ui::new(false);
    let reply = |read| Recorded {
        model: "model-a",
        usage: Some((100, read, 5)),
        usd: None,
        day: 0,
    };
    ui.transcript
        .update(true, 0, history(&[reply(0), reply(1), reply(0)], None)?);
    ui.modal = Some(ActiveModal::Usage(Pane::at(Tab::Cache)));
    let text = draw(&mut ui, 100, 40)?;
    assert!(text.contains("▁▂▁"), "{text}");
    Ok(())
}

#[test]
fn privacy_is_a_muted_footer_below_a_rule_not_a_sixth_setting() -> Result {
    let p = crate::transcript::palette::Palette::new(false);
    let picker = crate::settings::Picker::default();
    let values = crate::settings::Preferences::default().values;
    let rows = super::tabs::config(&picker, values, 60, p);
    let text = |row: &ratatui::text::Line<'_>| {
        row.spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect::<String>()
    };
    let at = |needle: &str| rows.iter().position(|row| text(row).contains(needle));
    let (last, rule, privacy) = (at("Input mode"), at("────"), at("Privacy"));
    assert!(
        last < rule && rule < privacy && last.is_some(),
        "{last:?} {rule:?} {privacy:?}"
    );
    let privacy = rows
        .get(privacy.ok_or("no privacy note")?)
        .ok_or("no row")?;
    assert!(privacy
        .spans
        .iter()
        .all(|span| span.style.fg == Some(p.muted)));
    assert!(!rows
        .iter()
        .any(|row| text(row).starts_with("  Usage history")));
    Ok(())
}
