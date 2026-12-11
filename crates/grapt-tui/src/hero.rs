//! Branded empty-session opening hero: the 5-row Stronger-gradient pixel `>`
//! mark beside version, model/effort (or `/connect` hint), and location.
//! Renders inside the transcript viewport only while the conversation is empty,
//! so the first message scrolls it away naturally without a permanent header.
use crate::transcript::{markdown::literal, palette::Palette};
use crate::ui::Ui;
use grapt_client::cells;
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
    Frame,
};

type Cell = (&'static str, Option<(u8, u8, u8)>, Option<(u8, u8, u8)>);

/// Exact 5-row × 11-column Stronger-gradient half-block `>` ribbon mark.
const LOGO: [[Cell; 11]; 5] = [
    [
        ("▀", Some((255, 26, 140)), None),
        ("▀", Some((255, 34, 145)), Some((255, 39, 149))),
        ("▄", Some((255, 47, 154)), None),
        ("▄", Some((255, 55, 159)), None),
        ("▄", Some((255, 63, 164)), None),
        (" ", None, None),
        (" ", None, None),
        (" ", None, None),
        (" ", None, None),
        (" ", None, None),
        (" ", None, None),
    ],
    [
        (" ", None, None),
        (" ", None, None),
        (" ", None, None),
        ("▀", Some((255, 60, 162)), None),
        ("▀", Some((255, 68, 167)), None),
        ("▀", Some((255, 76, 172)), Some((255, 81, 175))),
        ("▀", Some((255, 84, 176)), Some((255, 90, 179))),
        ("▀", Some((255, 93, 181)), Some((255, 99, 184))),
        ("▄", Some((255, 107, 188)), None),
        ("▄", Some((255, 116, 192)), None),
        (" ", None, None),
    ],
    [
        (" ", None, None),
        (" ", None, None),
        (" ", None, None),
        (" ", None, None),
        (" ", None, None),
        (" ", None, None),
        (" ", None, None),
        ("▀", Some((255, 105, 187)), Some((255, 111, 190))),
        ("▀", Some((255, 113, 191)), Some((255, 119, 194))),
        ("▀", Some((255, 122, 195)), Some((255, 128, 198))),
        ("▀", Some((255, 131, 199)), Some((255, 137, 202))),
    ],
    [
        (" ", None, None),
        (" ", None, None),
        (" ", None, None),
        ("▄", Some((200, 23, 135)), None),
        ("▄", Some((187, 21, 133)), None),
        ("▀", Some((163, 17, 120)), Some((173, 19, 126))),
        ("▀", Some((148, 15, 112)), Some((255, 114, 191))),
        ("▀", Some((255, 117, 193)), Some((255, 123, 196))),
        ("▀", Some((255, 125, 197)), None),
        ("▀", Some((255, 134, 201)), None),
        (" ", None, None),
    ],
    [
        ("▄", Some((240, 32, 143)), None),
        ("▀", Some((235, 31, 142)), Some((240, 32, 143))),
        ("▀", Some((222, 28, 139)), None),
        ("▀", Some((209, 25, 137)), None),
        ("▀", Some((196, 23, 134)), None),
        (" ", None, None),
        (" ", None, None),
        (" ", None, None),
        (" ", None, None),
        (" ", None, None),
        (" ", None, None),
    ],
];

fn logo_spans(row: usize, bg: Color) -> Vec<Span<'static>> {
    LOGO[row]
        .iter()
        .map(|&(glyph, fg, cell_bg)| {
            let mut style = Style::default().bg(bg);
            if let Some((r, g, b)) = fg {
                style = style.fg(Color::Rgb(r, g, b));
            }
            if let Some((r, g, b)) = cell_bg {
                style = style.bg(Color::Rgb(r, g, b));
            }
            Span::styled(glyph, style)
        })
        .collect()
}

fn short_dir(directory: &str, max_width: usize) -> String {
    let clean = literal(directory).replace('\n', " ");
    let clean = clean
        .strip_prefix("//?/")
        .or_else(|| clean.strip_prefix(r"\\?\"))
        .unwrap_or(&clean);
    if cells::cells(clean) <= max_width {
        return clean.to_owned();
    }
    if max_width <= 1 {
        return cells::tail(clean, max_width);
    }
    format!("…{}", cells::tail(clean, max_width - 1))
}

fn model_line(ui: &Ui, p: Palette, max_width: usize) -> Vec<Span<'static>> {
    if let Some(model) = &ui.model {
        let id = literal(grapt_client::wire::Spelled::spelled(&model.id)).replace('\n', " ");
        let effort = model
            .variant
            .as_ref()
            .or(model.default_effort.as_ref())
            .map(|e| literal(grapt_client::wire::Spelled::spelled(e)).replace('\n', " "));
        let mut spans = vec![Span::styled(
            cells::cut(&id, max_width),
            p.normal().add_modifier(Modifier::BOLD),
        )];
        if let Some(effort) = effort {
            let suffix = format!(" · {effort}");
            let rem = max_width.saturating_sub(cells::cells(&id));
            if rem >= 4 {
                spans.push(Span::styled(
                    cells::cut(&suffix, rem),
                    p.normal().fg(p.muted),
                ));
            }
        }
        spans
    } else if matches!(
        ui.launch.readiness,
        crate::launch::Readiness::Connecting | crate::launch::Readiness::Loading
    ) || ui.status.contains("Loading")
        || ui.status.contains("Connecting")
    {
        vec![Span::styled(
            cells::cut("Loading models…", max_width),
            p.normal().fg(p.muted),
        )]
    } else if ui.connect.zero_connections() {
        vec![
            Span::styled("No provider · ", p.normal().fg(p.muted)),
            Span::styled("/connect", p.normal().fg(p.accent)),
            Span::styled(" to add one", p.normal().fg(p.muted)),
        ]
    } else {
        vec![
            Span::styled("No model selected · ", p.normal().fg(p.muted)),
            Span::styled("/models", p.normal().fg(p.accent)),
            Span::styled(" to pick one", p.normal().fg(p.muted)),
        ]
    }
}

pub fn draw(ui: &Ui, frame: &mut Frame<'_>, area: Rect, p: Palette) {
    if area.height < 5 || area.width < 20 {
        return;
    }
    let wide = area.width >= 36;
    let info_width = usize::from(area.width).saturating_sub(if wide { 15 } else { 2 });
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(11);
    lines.push(Line::default());

    let version = concat!(" v", env!("CARGO_PKG_VERSION"));
    let dir = ui.directory.as_deref().unwrap_or("");
    let location = if dir.is_empty() {
        String::new()
    } else {
        short_dir(dir, info_width)
    };

    if wide {
        for row in 0..5 {
            let mut spans = logo_spans(row, p.background);
            spans.push(Span::styled("   ", p.normal()));
            match row {
                1 => {
                    spans.push(Span::styled(
                        "grapt",
                        p.normal().fg(p.accent).add_modifier(Modifier::BOLD),
                    ));
                    spans.push(Span::styled(version, p.normal().fg(p.muted)));
                }
                2 => spans.extend(model_line(ui, p, info_width)),
                3 if !location.is_empty() => {
                    spans.push(Span::styled(location.clone(), p.normal().fg(p.muted)));
                }
                _ => {}
            }
            lines.push(Line::from(spans));
        }
    } else {
        lines.push(Line::from(vec![
            Span::styled(
                "grapt",
                p.normal().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(version, p.normal().fg(p.muted)),
        ]));
        lines.push(Line::from(model_line(ui, p, info_width)));
        if !location.is_empty() {
            lines.push(Line::styled(location, p.normal().fg(p.muted)));
        }
    }

    if area.height >= 10 {
        lines.push(Line::default());
        lines.push(Line::default());
        lines.push(Line::styled(
            "  Ask for a change, a fix, or an explanation.",
            p.normal().fg(p.muted),
        ));
        lines.push(Line::from(vec![
            Span::styled("  /", p.normal().fg(p.text)),
            Span::styled(" commands   ", p.normal().fg(p.muted)),
            Span::styled("@", p.normal().fg(p.text)),
            Span::styled(" add files   ", p.normal().fg(p.muted)),
            Span::styled("Ctrl+P", p.normal().fg(p.text)),
            Span::styled(" commands", p.normal().fg(p.muted)),
        ]));
    }

    frame.render_widget(Paragraph::new(lines).style(p.normal()), area);
}

#[cfg(test)]
mod tests {
    use crate::ui::Ui;
    use grapt_client::{
        wire::{decode_model_variant, model_id, provider_id, ModelCapabilities, ModelRow},
        SliceKind,
    };
    use ratatui::{backend::TestBackend, style::Color, Terminal};

    fn render_screen(
        ui: &mut Ui,
        width: u16,
        height: u16,
    ) -> Result<(String, ratatui::buffer::Buffer), Box<dyn std::error::Error>> {
        let mut terminal = Terminal::new(TestBackend::new(width, height))?;
        terminal.draw(|frame| ui.draw(frame))?;
        let buffer = terminal.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        Ok((out, buffer))
    }

    #[test]
    fn empty_session_shows_branded_hero_and_honest_model_or_connect_hint(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut ui = Ui::new(false);
        ui.status = "Connected; choose agent and model".into();
        ui.directory = Some("/work/grapt".into());
        let (screen, buffer) = render_screen(&mut ui, 80, 24)?;
        assert!(
            screen.contains("grapt v"),
            "missing hero wordmark:\n{screen}"
        );
        assert!(
            screen.contains("/models"),
            "connected profile without a chosen model must point to /models, not /connect:\n{screen}"
        );
        assert!(
            !screen.contains("No provider"),
            "must not claim no provider before catalog confirms zero connections:\n{screen}"
        );
        assert!(
            screen.contains("/work/grapt"),
            "missing directory:\n{screen}"
        );
        assert!(
            screen.contains("Ask grapt anything"),
            "missing placeholder:\n{screen}"
        );
        assert!(
            screen.contains("? shortcuts"),
            "missing minimal footer:\n{screen}"
        );
        assert!(
            !screen.contains("Service notice"),
            "routine initial state must not show error banner:\n{screen}"
        );
        assert!(
            !screen.contains("New session"),
            "permanent header must be gone:\n{screen}"
        );
        assert_eq!(
            buffer[(0, 0)].bg,
            Color::Reset,
            "canvas must stay terminal-native"
        );
        // Real catalog failure must keep its Service notice banner visible.
        ui.status = "No model available: Catalog refresh failed: timeout".into();
        let (failed, _) = render_screen(&mut ui, 80, 24)?;
        assert!(
            failed.contains("Service notice"),
            "catalog failure must keep Service notice banner:\n{failed}"
        );
        assert!(
            !failed.contains("No provider"),
            "catalog failure must not misreport zero providers:\n{failed}"
        );
        Ok(())
    }

    #[test]
    fn hero_shows_active_model_and_scrolls_away_once_transcript_has_messages(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut ui = Ui::new(false);
        ui.status = "Connected".into();
        ui.directory = Some("/work/grapt".into());
        ui.model = Some(ModelRow {
            id: model_id("claude-opus-5-5")?,
            name: "Claude Opus 5.5".into(),
            provider_id: provider_id("anthropic")?,
            variant: decode_model_variant(
                br#"{"model":{"id":"claude-opus-5-5","providerID":"anthropic","variant":"high"}}"#,
            )?,
            context_window: Some(200_000),
            default_effort: None,
            enabled: true,
            capabilities: ModelCapabilities {
                tools: Some(true),
                input_text: Some(true),
                output_text: Some(true),
            },
        });
        let (opening, _) = render_screen(&mut ui, 80, 24)?;
        assert!(
            opening.contains("claude-opus-5-5"),
            "missing hero model:\n{opening}"
        );
        assert!(opening.contains("high"), "missing hero effort:\n{opening}");
        assert!(
            opening.contains("auto"),
            "missing pink mode label:\n{opening}"
        );

        ui.transcript.update(
            true,
            0,
            vec![crate::test_support::slice(
                SliceKind::User,
                0,
                "fix the test",
                true,
            )],
        );
        let (active, _) = render_screen(&mut ui, 80, 24)?;
        assert!(
            active.contains("fix the test"),
            "missing user message:\n{active}"
        );
        assert!(
            !active.contains("Ask for a change"),
            "hero must disappear once transcript is non-empty:\n{active}"
        );
        Ok(())
    }
}
