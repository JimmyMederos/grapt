use super::*;
use crate::transcript::view::Transcript;
use grapt_client::{wire, Bounds, SessionView, SliceKind};
use ratatui::{backend::TestBackend, widgets::Paragraph, Terminal};
use serde_json::json;

fn assistant(
    index: usize,
    finish: Option<wire::DurableFinish>,
    created: u64,
    completed: Option<u64>,
) -> Result<grapt_api::wire::SessionMessageInfoDto, Box<dyn std::error::Error>> {
    let dto =
        wire::assistant_message(&format!("msg_{index:012}"), &[], finish, Some((1, 2)), None)?;
    let mut value = serde_json::to_value(dto)?;
    value["time"] = json!({"created":created});
    if let Some(completed) = completed {
        value["time"]["completed"] = completed.into();
    }
    value["observedUsage"] = json!({"inputTotal":7545,"cacheRead":7065,"output":139});
    value["metadata"] = json!({"estimatedCost":{
        "status":"estimated","usd":0.00023575,"policy":"pinned",
        "scope":"assistant-message-api-equivalent"
    }});
    Ok(grapt_api::wire::SessionMessageInfoDto::Assistant(Box::new(
        serde_json::from_value(value)?,
    )))
}

fn fold(
    rows: Vec<grapt_api::wire::SessionMessageInfoDto>,
) -> Result<SessionView, Box<dyn std::error::Error>> {
    let bytes = wire::encode_messages(rows, None)?;
    let page = wire::decode_messages(&bytes)?;
    let mut view = SessionView::new(&wire::session_id("ses_000000000001")?);
    for message in &page.messages {
        view.apply_durable(message, Bounds::PRODUCTION)?;
    }
    Ok(view)
}

fn footer(view: &SessionView) -> Result<&AssistantFooter, Box<dyn std::error::Error>> {
    view.slices
        .iter()
        .find_map(|slice| slice.footer.as_deref())
        .ok_or_else(|| "completed footer missing".into())
}

#[test]
fn ordered_public_reply_content_precedes_its_single_usage_footer(
) -> Result<(), Box<dyn std::error::Error>> {
    // Keep tagged content in the typed codec. Generic Value maps sort "text"
    // before "type", which is not the public discriminant-first wire format.
    let view = fold(vec![wire::assistant_message(
        "msg_000000000001",
        &[wire::MessageItem::Text("The completed reply".into())],
        Some(wire::DurableFinish::Stop),
        Some((12, 7)),
        None,
    )?])?;
    let mut transcript = Transcript::new();
    transcript.update(true, 0, view.slices);
    let rows = transcript.visible(110, 20, Palette::new(false));
    let text: Vec<_> = rows.iter().map(ToString::to_string).collect();
    let reply = text
        .iter()
        .position(|row| row.contains("The completed reply"))
        .ok_or("reply absent")?;
    let footer = text
        .iter()
        .position(|row| row.contains("12 in · 7 out"))
        .ok_or("usage absent")?;
    assert!(reply < footer);
    assert_eq!(
        text.iter()
            .filter(|row| row.contains("12 in · 7 out"))
            .count(),
        1
    );
    Ok(())
}

#[test]
fn public_dto_to_transcript_retains_completion_and_usage() -> Result<(), Box<dyn std::error::Error>>
{
    let view = fold(vec![
        wire::user_message("msg_000000000001", "Question")?,
        assistant(2, Some(wire::DurableFinish::Stop), 1000, Some(4000))?,
    ])?;
    let info = footer(&view)?;
    assert_eq!(info.execution_started_ms, Some(1000));
    assert_eq!(info.completed_ms, Some(4000));
    let local_time = completion::summary(
        info.execution_started_ms,
        info.completed_ms,
        info.outcome.as_ref(),
    )
    .ok_or("completion missing")?;
    let expected = format!("  {local_time} · 7.5k in · 139 out");
    for light in [false, true] {
        let palette = Palette::new(light);
        let mut transcript = Transcript::new();
        transcript.update(true, 0, view.slices.clone());
        let mut actual = Terminal::new(TestBackend::new(110, 30))?;
        actual.draw(|frame| transcript.paint(frame, frame.area(), palette))?;
        let buffer = actual.backend().buffer();
        let row = (0..30)
            .find(|y| {
                (0..110)
                    .map(|x| buffer[(x, *y)].symbol())
                    .collect::<String>()
                    .starts_with(&expected)
            })
            .ok_or("footer text missing from real transcript")?;
        assert_eq!(buffer[(2, row)].fg, palette.muted);
        assert_eq!(buffer[(2, row)].bg, palette.background);
        assert!(!buffer[(2, row)]
            .modifier
            .contains(ratatui::style::Modifier::BOLD));
        // Re-listing reconciles the same typed assistant, without duplicates.
        transcript.reconcile(view.slices.clone());
        actual.draw(|frame| transcript.paint(frame, frame.area(), palette))?;
        let count = (0..30)
            .filter(|y| {
                (0..110)
                    .map(|x| actual.backend().buffer()[(x, *y)].symbol())
                    .collect::<String>()
                    .contains("94% cached")
            })
            .count();
        assert_eq!(count, 1);
    }
    Ok(())
}

#[test]
fn completion_span_shares_one_wrapping_footer_without_a_heading(
) -> Result<(), Box<dyn std::error::Error>> {
    let view = fold(vec![assistant(
        1,
        Some(wire::DurableFinish::Stop),
        1,
        Some(4),
    )?])?;
    let palette = Palette::new(false);
    for width in [1, 4, 28, 160] {
        let rows = lines(
            footer(&view)?,
            width,
            palette,
            Some(Span::styled(
                "Worked for 1m 2s · done 13:24",
                palette.normal().fg(palette.muted),
            )),
        );
        let mut terminal = Terminal::new(TestBackend::new(width, rows.len() as u16))?;
        terminal.draw(|frame| frame.render_widget(Paragraph::new(rows.clone()), frame.area()))?;
        let text = rows
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .skip(1)
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<String>();
        assert!(text.contains("Worked for 1m 2s · done 13:24"));
        // The model and cost are the reply's details, not its footer.
        assert!(!text.contains("m1") && !text.contains("$0.0002"), "{text}");
        if width >= 40 {
            assert!(text.contains("94% cached"), "{text}");
        }
        assert!(!text.contains("Grapt"));
        assert!(rows.iter().all(|line| line.width() <= usize::from(width)));
    }
    Ok(())
}

#[test]
fn unknowns_are_not_zero_and_zero_input_has_no_cache_percentage(
) -> Result<(), Box<dyn std::error::Error>> {
    let view = fold(vec![assistant(
        1,
        Some(wire::DurableFinish::Stop),
        1,
        Some(4),
    )?])?;
    let mut info = footer(&view)?.clone();
    info.input = Some(0);
    info.output = Some(0);
    info.cache_read = Some(0);
    info.estimated_usd = Some(0.0);
    let text = details(&info).join("\n");
    assert!(text.contains("Input        0 tokens"), "{text}");
    assert!(text.contains("Output       0 tokens"), "{text}");
    assert!(
        text.contains("Cache reads  no input tokens, so no cache share"),
        "{text}"
    );
    assert!(
        text.contains("Cost         $0.000000 USD estimated"),
        "{text}"
    );
    info.input = None;
    info.output = None;
    info.cache_read = None;
    info.estimated_usd = None;
    let text = details(&info).join("\n");
    assert!(text.contains("Input        not reported"), "{text}");
    assert!(text.contains("Output       not reported"), "{text}");
    assert!(
        text.contains("Cache reads  not reported for this reply"),
        "{text}"
    );
    assert!(text.contains("Cost         unavailable"), "{text}");
    info.estimated_usd = Some(0.0000001);
    assert!(details(&info)
        .join("\n")
        .contains("<$0.000001 USD estimated"));
    let missing = fold(vec![wire::assistant_message(
        "msg_000000000002",
        &[],
        Some(wire::DurableFinish::Stop),
        None,
        None,
    )?])?;
    let missing = footer(&missing)?;
    assert_eq!(
        (
            missing.input,
            missing.output,
            missing.cache_read,
            missing.estimated_usd
        ),
        (None, None, None, None)
    );
    Ok(())
}

#[test]
fn switching_history_preserves_each_reply_model_and_usage() -> Result<(), Box<dyn std::error::Error>>
{
    let first = assistant(1, Some(wire::DurableFinish::Stop), 1, Some(2))?;
    let second = assistant(2, Some(wire::DurableFinish::Stop), 3, None)?;
    let mut changed = serde_json::to_value(second)?;
    changed["model"]["id"] = "different-model".into();
    changed["model"]["providerID"] = "different-provider".into();
    let second = grapt_api::wire::SessionMessageInfoDto::Assistant(Box::new(
        serde_json::from_value(changed)?,
    ));
    let view = fold(vec![first, second])?;
    let footers: Vec<_> = view
        .slices
        .iter()
        .filter_map(|s| s.footer.as_deref())
        .collect();
    assert_eq!(footers.len(), 2);
    assert!(details(footers[0]).contains(&"Model        p1/m1".to_owned()));
    assert!(
        details(footers[1]).contains(&"Model        different-provider/different-model".to_owned())
    );
    assert_eq!(footers[1].completed_ms, None);
    assert_ne!(footers[0].message, footers[1].message);
    Ok(())
}

#[test]
fn timing_spans_tool_steps_only_after_a_known_input_and_never_reuses_an_old_execution(
) -> Result<(), Box<dyn std::error::Error>> {
    let tool = assistant(2, Some(wire::DurableFinish::ToolCalls), 1000, Some(2000))?;
    let done = assistant(3, Some(wire::DurableFinish::Stop), 3000, Some(4000))?;
    let view = fold(vec![
        wire::user_message("msg_000000000001", "Question")?,
        tool.clone(),
        done.clone(),
    ])?;
    assert_eq!(
        view.slices
            .iter()
            .filter(|s| s.kind == SliceKind::AssistantFooter)
            .count(),
        1
    );
    assert_eq!(footer(&view)?.execution_started_ms, Some(1000));
    assert_eq!(footer(&view)?.created_ms, Some(3000));
    assert_eq!(footer(&fold(vec![tool, done])?)?.execution_started_ms, None);
    let view = fold(vec![
        wire::user_message("msg_000000000001", "Question")?,
        assistant(2, Some(wire::DurableFinish::Stop), 1000, Some(2000))?,
        assistant(3, Some(wire::DurableFinish::Stop), 3000, Some(4000))?,
    ])?;
    assert_eq!(
        view.slices
            .last()
            .and_then(|s| s.footer.as_deref())
            .ok_or("last missing")?
            .execution_started_ms,
        None
    );
    for finish in [
        None,
        Some(wire::DurableFinish::Unknown),
        Some(wire::DurableFinish::ToolCalls),
    ] {
        let view = fold(vec![assistant(1, finish, 1, Some(2))?])?;
        assert!(!view
            .slices
            .iter()
            .any(|s| s.kind == SliceKind::AssistantFooter));
    }
    Ok(())
}

#[test]
fn unpaired_cache_reads_never_borrow_the_legacy_input_denominator(
) -> Result<(), Box<dyn std::error::Error>> {
    for read in [0, 50] {
        let message = wire::assistant_message(
            "msg_000000000001",
            &[],
            Some(wire::DurableFinish::Stop),
            Some((100, 2)),
            None,
        )?;
        let mut value = serde_json::to_value(message)?;
        value["observedUsage"] = json!({"cacheRead":read});
        let message = grapt_api::wire::SessionMessageInfoDto::Assistant(Box::new(
            serde_json::from_value(value)?,
        ));
        let view = fold(vec![message])?;
        let text = details(footer(&view)?).join("\n");
        assert!(text.contains("Input        100 tokens"), "{text}");
        assert!(text.contains("Output       2 tokens"), "{text}");
        assert!(
            text.contains("Cache reads  not reported for this reply"),
            "{text}"
        );
    }
    Ok(())
}

#[test]
fn reply_footer_stays_visible_between_distinct_folded_tool_runs(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut messages = Vec::new();
    for (index, finish) in [
        (1, wire::DurableFinish::Stop),
        (2, wire::DurableFinish::ToolCalls),
    ] {
        let tool = wire::DurableTool {
            duration_ms: None,
            id: wire::tool_call_id(&format!("call_{index}"))?,
            name: "shell".into(),
            state: wire::DurableToolState::Completed {
                input: "{}".into(),
                output: "retained command output".into(),
            },
            progress: Vec::new(),
        };
        messages.push(wire::assistant_message(
            &format!("msg_{index:012}"),
            &[wire::MessageItem::Tool(tool)],
            Some(finish),
            Some((12, 7)),
            None,
        )?);
    }
    let view = fold(messages)?;
    let mut transcript = Transcript::new();
    transcript.update(true, 0, view.slices.clone());
    for reconcile in [false, true] {
        if reconcile {
            transcript.reconcile(view.slices.clone());
        }
        let rows = transcript.visible(120, 40, Palette::new(false));
        let text: Vec<_> = rows.iter().map(ToString::to_string).collect();
        let tools: Vec<_> = text
            .iter()
            .enumerate()
            .filter_map(|(index, row)| row.contains("Ran   command").then_some(index))
            .collect();
        let usage: Vec<_> = text
            .iter()
            .enumerate()
            .filter_map(|(index, row)| row.contains("12 in · 7 out").then_some(index))
            .collect();
        assert_eq!(tools.len(), 2);
        assert_eq!(usage.len(), 1);
        assert!(tools[0] < usage[0] && usage[0] < tools[1]);
    }
    Ok(())
}

#[test]
fn completion_uses_execution_time_in_the_single_wrapped_reply_footer(
) -> Result<(), Box<dyn std::error::Error>> {
    let view = fold(vec![
        wire::user_message("msg_000000000001", "Question")?,
        assistant(
            2,
            Some(wire::DurableFinish::ToolCalls),
            10_000,
            Some(15_000),
        )?,
        assistant(3, Some(wire::DurableFinish::Stop), 20_000, Some(75_000))?,
    ])?;
    let mut transcript = Transcript::new();
    transcript.update(true, 0, view.slices.clone());
    for width in [120, 45] {
        for reconcile in [false, true] {
            if reconcile {
                transcript.reconcile(view.slices.clone());
            }
            let rows = transcript.visible(width, 40, Palette::new(false));
            let text = rows
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(text.matches("Worked for 1m 5s").count(), 1, "{text}");
            assert!(text.contains("AM") || text.contains("PM"), "{text}");
            assert_eq!(text.matches("94% cached").count(), 1, "{text}");
            assert!(rows.iter().all(|row| row.width() <= usize::from(width)));
        }
    }
    let view = fold(vec![assistant(
        4,
        Some(wire::DurableFinish::Stop),
        20_000,
        Some(75_000),
    )?])?;
    let unknown = footer(&view)?;
    let unknown_text = completion(unknown, Palette::new(false))
        .map(|span| span.content.into_owned())
        .ok_or("completion missing")?;
    assert!(
        !unknown_text.contains("Worked for")
            && (unknown_text.ends_with("AM") || unknown_text.ends_with("PM")),
        "{unknown_text}"
    );
    let view = fold(vec![assistant(
        5,
        Some(wire::DurableFinish::Stop),
        20_000,
        None,
    )?])?;
    assert!(completion(footer(&view)?, Palette::new(false)).is_none());
    Ok(())
}

#[test]
fn audit_interrupted_footer_keeps_its_outcome_after_render_and_reconcile(
) -> Result<(), Box<dyn std::error::Error>> {
    // The audit's e819444e run-04 history and frame 15-after-escape, reduced to
    // the interrupted exchange and footer row. Only the incorrect label changes.
    let page = wire::decode_messages(include_bytes!("audit-interrupted.json"))?;
    let mut view = SessionView::new(&wire::session_id("ses_000000000001")?);
    for message in &page.messages {
        view.apply_durable(message, Bounds::PRODUCTION)?;
    }
    assert_eq!(
        footer(&view)?.outcome,
        Some(grapt_client::Outcome::Interrupted)
    );
    let expected_time = completion::summary(
        footer(&view)?.execution_started_ms,
        footer(&view)?.completed_ms,
        footer(&view)?.outcome.as_ref(),
    )
    .ok_or("interrupted completion missing")?;
    // The model is the status line's; this reply's own is in its details.
    let expected = expected_time.clone();
    let mut transcript = Transcript::new();
    transcript.update(true, 0, view.slices.clone());
    for light in [false, true] {
        let palette = Palette::new(light);
        for width in [120, 45, 28] {
            for reconcile in [false, true] {
                if reconcile {
                    transcript.reconcile(view.slices.clone());
                }
                let rows = transcript.visible(width, 40, palette);
                let joined = rows
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n");
                assert_eq!(joined.matches("Worked for 1s").count(), 1, "{joined}");
                assert!(!joined.contains(" · done "), "{joined}");
                let rendered_footer = reply(footer(&view)?, width, palette);
                let flat = rendered_footer
                    .iter()
                    .flat_map(|line| line.spans.iter().skip(1))
                    .map(|span| span.content.as_ref())
                    .collect::<String>();
                assert_eq!(flat, expected);
                assert!(rows.iter().all(|row| row.width() <= usize::from(width)));
                let mut terminal = Terminal::new(TestBackend::new(width, 40))?;
                terminal.draw(|frame| transcript.paint(frame, frame.area(), palette))?;
                let buffer = terminal.backend().buffer();
                for (y, line) in rows.iter().enumerate() {
                    let painted = (0..width)
                        .map(|x| buffer[(x, y as u16)].symbol())
                        .collect::<String>();
                    assert_eq!(painted.trim_end(), line.to_string().trim_end());
                }
            }
        }
    }
    Ok(())
}

#[test]
fn public_terminal_not_usage_selects_the_footer_label() -> Result<(), Box<dyn std::error::Error>> {
    for (finish, error, expected) in [
        (None, Some(("aborted", "Step interrupted")), "interrupted"),
        (None, Some(("aborted", "Permission declined")), "failed"),
        (None, Some(("other", "Step interrupted")), "failed"),
        (Some("stop"), None, "done"),
        (Some("error"), None, "failed"),
    ] {
        for known_usage in [false, true] {
            let mut value: serde_json::Value =
                serde_json::from_str(include_str!("audit-interrupted.json"))?;
            let message = &mut value["data"][1];
            message
                .as_object_mut()
                .ok_or("assistant object")?
                .remove("error");
            if let Some(finish) = finish {
                message["finish"] = finish.into();
            }
            if let Some((kind, text)) = error {
                message["error"] = json!({"type":kind, "message":text});
            }
            if known_usage {
                message["observedUsage"] = json!({"inputTotal":100, "cacheRead":50, "output":7});
            }
            // Generic Value maps reorder the public union discriminator. Encode
            // typed DTOs, as the server does, before testing the real decoder.
            let view = fold(vec![
                wire::user_message("msg_000000000001", "Review the change")?,
                grapt_api::wire::SessionMessageInfoDto::Assistant(Box::new(
                    serde_json::from_value(message.clone())?,
                )),
            ])?;
            let rows = reply(footer(&view)?, 160, Palette::new(false));
            let text = rows.iter().map(ToString::to_string).collect::<String>();
            assert!(text.contains("Worked for 1s · "), "{text}");
            if expected == "done" {
                assert!(
                    !text.contains("failed") && !text.contains("interrupted"),
                    "{text}"
                );
            } else {
                assert!(text.contains(&format!(" · {expected} ")), "{text}");
            }
            if known_usage {
                assert!(text.contains("100 in · 7 out"), "{text}");
                assert!(text.trim_end().ends_with("50% cached"), "{text}");
            } else {
                assert!(!text.contains("—") && !text.contains("API est."), "{text}");
            }
        }
    }
    Ok(())
}

/// A completed reply on `model` with its own measured usage.
fn reply_on(
    index: usize,
    model: &str,
    usage: serde_json::Value,
) -> Result<grapt_api::wire::SessionMessageInfoDto, Box<dyn std::error::Error>> {
    let mut value = serde_json::to_value(assistant(
        index,
        Some(wire::DurableFinish::Stop),
        1_000 * index as u64,
        Some(1_000 * index as u64 + 500),
    )?)?;
    value["model"]["id"] = model.into();
    value["observedUsage"] = usage;
    Ok(grapt_api::wire::SessionMessageInfoDto::Assistant(Box::new(
        serde_json::from_value(value)?,
    )))
}

#[test]
fn a_measured_zero_no_input_and_unreported_usage_never_read_alike(
) -> Result<(), Box<dyn std::error::Error>> {
    let view = fold(vec![assistant(
        1,
        Some(wire::DurableFinish::Stop),
        1,
        Some(4),
    )?])?;
    let base = footer(&view)?.clone();
    let shown = |info: &AssistantFooter| {
        reply(info, 120, Palette::new(false))
            .iter()
            .map(ToString::to_string)
            .collect::<String>()
    };
    let detail = |info: &AssistantFooter| details(info).join("\n");

    let mut zero = base.clone();
    (zero.input, zero.cache_read) = (Some(100), Some(0));
    assert_eq!(
        CacheShare::of(&zero),
        CacheShare::Measured {
            read: 0,
            input: 100
        }
    );
    assert!(
        shown(&zero).trim_end().ends_with("0% cached"),
        "{}",
        shown(&zero)
    );
    assert!(detail(&zero).contains("0 of 100 input tokens read from cache · 0% cached"));

    let mut empty = base.clone();
    (empty.input, empty.cache_read) = (Some(0), Some(0));
    assert_eq!(CacheShare::of(&empty), CacheShare::NoInput);
    assert!(!shown(&empty).contains("cached"), "{}", shown(&empty));
    assert!(detail(&empty).contains("no input tokens, so no cache share"));

    for (input, read) in [(None, None), (Some(100), None), (None, Some(5))] {
        let mut missing = base.clone();
        (missing.input, missing.cache_read) = (input, read);
        assert_eq!(CacheShare::of(&missing), CacheShare::Unreported);
        assert!(!shown(&missing).contains("cached"), "{}", shown(&missing));
        assert!(!shown(&missing).contains("0%"));
        assert!(detail(&missing).contains("Cache reads  not reported for this reply"));
    }
    // More read than input is the provider's inconsistency, never a share.
    for (input, read) in [(Some(10), Some(11)), (Some(0), Some(3))] {
        let mut odd = base.clone();
        (odd.input, odd.cache_read) = (input, read);
        assert!(matches!(
            CacheShare::of(&odd),
            CacheShare::Inconsistent { .. }
        ));
        assert!(!shown(&odd).contains("cached"), "{}", shown(&odd));
        assert!(detail(&odd).contains("provider reported more cached than total input"));
    }
    let mut unknown = base.clone();
    (unknown.input, unknown.output) = (None, None);
    assert!(detail(&unknown).contains("Input        not reported"));
    assert!(detail(&unknown).contains("Output       not reported"));

    // A sliver is not rounded to a measured zero, nor nearly all to all.
    for (read, expected) in [(1, "1%"), (999, "99%"), (1000, "100%"), (980, "98%")] {
        let share = CacheShare::Measured { read, input: 1000 };
        assert_eq!(share.percent().as_deref(), Some(expected));
    }
    Ok(())
}

/// Screen text of `ui` drawn at `width`×`height`.
fn screen(
    ui: &mut crate::ui::Ui,
    width: u16,
    height: u16,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let mut terminal = Terminal::new(TestBackend::new(width, height))?;
    terminal.draw(|frame| ui.draw(frame))?;
    let buffer = terminal.backend().buffer();
    Ok((0..height)
        .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
        .collect())
}

/// Click the cell at zero-based `(column, row)`.
fn click(ui: &mut crate::ui::Ui, column: u16, row: u16) -> Result<(), Box<dyn std::error::Error>> {
    for (kind, end) in [(0, 'M'), (0, 'm')] {
        let report = format!("\x1b[<{kind};{};{}{end}", column + 1, row + 1);
        let Some(crossterm::event::Event::Mouse(event)) = crate::mouse::decode(report.as_bytes())?
        else {
            return Err("expected a mouse report".into());
        };
        crate::mouse::handle(event, ui);
    }
    Ok(())
}

/// Where `needle` is painted, as `(column, row)` in cells.
fn find(rows: &[String], needle: &str) -> Option<(u16, u16)> {
    rows.iter().enumerate().find_map(|(y, row)| {
        let at = row.find(needle)?;
        Some((
            u16::try_from(row[..at].width()).ok()?,
            u16::try_from(y).ok()?,
        ))
    })
}

#[test]
fn an_older_replys_cached_share_opens_that_replys_own_details(
) -> Result<(), Box<dyn std::error::Error>> {
    let view = fold(vec![
        wire::user_message("msg_000000000001", "First")?,
        reply_on(
            2,
            "model-then",
            json!({"inputTotal":1000,"cacheRead":980,"output":30}),
        )?,
        wire::user_message("msg_000000000003", "Second")?,
        reply_on(
            4,
            "model-now",
            json!({"inputTotal":200,"cacheRead":100,"output":9}),
        )?,
    ])?;
    // Light and dark, a short window and a narrow one: the older reply's
    // share opens its own model and counts, never the latest request's.
    for (light, width, height) in [
        (false, 100, 30),
        (true, 100, 30),
        (false, 100, 16),
        (true, 44, 30),
    ] {
        let mut ui = crate::ui::Ui::new(light);
        ui.transcript.update(true, 0, view.slices.clone());
        let rows = screen(&mut ui, width, height)?;
        let (column, row) = find(&rows, "98% cached").ok_or_else(|| rows.join("\n"))?;
        assert!(find(&rows, "50% cached").is_some(), "{}", rows.join("\n"));
        assert!(
            !rows.join("\n").contains("model-then"),
            "the model is not in the footer"
        );
        // The same row outside the share is not a target.
        click(&mut ui, 2, row)?;
        assert!(ui.modal.is_none(), "a footer's left side opened details");
        click(&mut ui, column + 1, row)?;
        assert!(
            ui.modal.is_some(),
            "the share did not open details at {width}x{height}"
        );
        // F4's Cache tab opens on that reply's own request.
        assert!(matches!(
            &ui.modal,
            Some(crate::ui::ActiveModal::Usage(pane))
                if pane.tab == crate::usage_report::Tab::Cache
                    && pane.reply.as_ref().map(|id| id.spelled()) == Some("msg_000000000002")
        ));
        let pane = screen(&mut ui, width, height)?.join("\n");
        assert!(pane.contains("model-then"), "{pane}");
        assert!(pane.contains("980 of 1000 input tokens"), "{pane}");
        assert!(
            !pane.contains("model-now") && !pane.contains("of 200"),
            "{pane}"
        );
    }
    Ok(())
}

#[test]
fn keyboard_focus_reaches_each_share_and_a_resize_leaves_no_stale_target(
) -> Result<(), Box<dyn std::error::Error>> {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let view = fold(vec![
        wire::user_message("msg_000000000001", "First")?,
        reply_on(
            2,
            "model-then",
            json!({"inputTotal":1000,"cacheRead":980,"output":30}),
        )?,
        wire::user_message("msg_000000000003", "Second")?,
        reply_on(
            4,
            "model-now",
            json!({"inputTotal":200,"cacheRead":100,"output":9}),
        )?,
    ])?;
    let mut ui = crate::ui::Ui::new(false);
    let (backend, _received, _) = crate::test_support::backend();
    ui.transcript.update(true, 0, view.slices.clone());
    screen(&mut ui, 100, 30)?;
    let back = KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT);
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    // Shift+Tab starts at the newest target, then walks back to the older.
    for (presses, model, other) in [
        (1, "model-now", "model-then"),
        (2, "model-then", "model-now"),
    ] {
        for _ in 0..presses {
            crate::keys::handle_key(back, &mut ui, &backend)?;
            screen(&mut ui, 100, 30)?;
        }
        crate::keys::handle_key(enter, &mut ui, &backend)?;
        let pane = screen(&mut ui, 100, 30)?.join("\n");
        assert!(pane.contains(model) && !pane.contains(other), "{pane}");
        // Resizing with details open neither panics nor moves them.
        for (width, height) in [(30, 8), (0, 0), (1, 1), (100, 30)] {
            screen(&mut ui, width, height)?;
        }
        assert!(screen(&mut ui, 100, 30)?.join("\n").contains(model));
        crate::keys::handle_key(crate::test_support::esc(), &mut ui, &backend)?;
        assert!(ui.modal.is_none());
        ui.transcript.clear_tool_focus();
    }

    // A click where a share was before a resize opens only what is there now.
    let wide = screen(&mut ui, 100, 30)?;
    let (column, row) = find(&wide, "98% cached").ok_or("share missing")?;
    let narrow = screen(&mut ui, 40, 12)?;
    click(&mut ui, column + 1, row)?;
    let there = narrow
        .get(usize::from(row))
        .is_some_and(|line| line.contains("cached"));
    assert_eq!(ui.modal.is_some(), there, "{}", narrow.join("\n"));
    Ok(())
}
