//! Branded empty-session opening hero: the 5-row Stronger-gradient pixel `>`
//! mark beside version, model/effort (or `/connect` hint), and location.
//! It heads the conversation's scroll space at the start of a Session's
//! history, so messages scroll it away naturally without a permanent header.
mod scroll;

pub use scroll::{Fit, Scroll};

use crate::transcript::{markdown::literal, palette::Palette};
use crate::ui::Ui;
use grapt_client::{cells, wire::Spelled};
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
    if let Some(model) = &ui.session.model {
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

/// Build the opening hero lines so they sit at the top of the conversation and
/// scroll off naturally row-by-row as messages fill the viewport.
pub fn lines(ui: &Ui, area: Rect, p: Palette) -> Vec<Line<'static>> {
    if area.height < 5 || area.width < 20 {
        return Vec::new();
    }
    let wide = area.width >= 48;
    let info_width = usize::from(area.width).saturating_sub(if wide { 15 } else { 2 });
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(11);
    lines.push(Line::default());

    let version = concat!(" v", env!("CARGO_PKG_VERSION"));
    let dir = ui.workspace.directory.as_deref().unwrap_or("");
    let branch = ui
        .workspace
        .git_branch
        .as_deref()
        .map(|b| literal(b).replace('\n', " "))
        .filter(|b| !b.is_empty());
    let location_spans = |max_w: usize| -> Vec<Span<'static>> {
        if dir.is_empty() {
            return Vec::new();
        }
        if let Some(branch) = &branch {
            let branch_w = cells::cells(branch);
            let reserve = branch_w + 4;
            if max_w > reserve + 6 {
                let dir_fit = short_dir(dir, max_w.saturating_sub(reserve));
                return vec![
                    Span::styled(dir_fit, p.normal().fg(p.muted)),
                    Span::styled(" on ", p.normal().fg(p.muted)),
                    Span::styled(branch.clone(), p.normal().fg(p.muted)),
                ];
            }
        }
        vec![Span::styled(short_dir(dir, max_w), p.normal().fg(p.muted))]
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
                3 => spans.extend(location_spans(info_width)),
                _ => {}
            }
            lines.push(Line::from(spans));
        }
    } else {
        // Below 48 cols: hide the pixel logo and collapse into one info line `grapt v0.1.0 · <model>`.
        let mut header = vec![
            Span::styled(
                "grapt",
                p.normal().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(version, p.normal().fg(p.muted)),
        ];
        if let Some(model) = &ui.session.model {
            let id = literal(model.id.spelled()).replace('\n', " ");
            let used = 5 + version.len() + 3;
            let rem = usize::from(area.width).saturating_sub(used);
            if rem >= 4 {
                header.push(Span::styled(" · ", p.normal().fg(p.faint())));
                header.push(Span::styled(cells::cut(&id, rem), p.normal().fg(p.text)));
            }
        }
        lines.push(Line::from(header));
    }

    if area.height >= 10 {
        append_help_lines(&mut lines, area.width, wide, p);
    }

    lines
}

fn append_help_lines(lines: &mut Vec<Line<'static>>, width: u16, wide: bool, p: Palette) {
    lines.push(Line::default());
    if wide {
        lines.push(Line::default());
    }
    let key_style = p.normal().fg(p.text).add_modifier(Modifier::BOLD);
    if width < 48 {
        lines.push(Line::styled(
            "Ask for a change, a fix, or",
            p.normal().fg(p.muted),
        ));
        lines.push(Line::from(vec![
            Span::styled("an explanation.  ", p.normal().fg(p.muted)),
            Span::styled("?", key_style),
            Span::styled(" shortcuts", p.normal().fg(p.muted)),
        ]));
    } else if width < 64 {
        lines.push(Line::styled(
            "  Ask for a change, a fix, or an explanation.",
            p.normal().fg(p.muted),
        ));
        lines.push(Line::from(vec![
            Span::styled("  /", key_style),
            Span::styled(" commands   ", p.normal().fg(p.muted)),
            Span::styled("@", key_style),
            Span::styled(" files   ", p.normal().fg(p.muted)),
            Span::styled("?", key_style),
            Span::styled(" shortcuts", p.normal().fg(p.muted)),
        ]));
    } else {
        lines.push(Line::styled(
            "  Ask for a change, a fix, or an explanation.",
            p.normal().fg(p.muted),
        ));
        lines.push(Line::from(vec![
            Span::styled("  /", key_style),
            Span::styled(" commands   ", p.normal().fg(p.muted)),
            Span::styled("@", key_style),
            Span::styled(" add files   ", p.normal().fg(p.muted)),
            Span::styled("Ctrl+P", key_style),
            Span::styled(" palette   ", p.normal().fg(p.muted)),
            Span::styled("?", key_style),
            Span::styled(" shortcuts", p.normal().fg(p.muted)),
        ]));
    }
    lines.push(Line::default());
}

pub fn draw_slice(lines: Vec<Line<'static>>, frame: &mut Frame<'_>, area: Rect, p: Palette) {
    if area.is_empty() || lines.is_empty() {
        return;
    }
    frame.render_widget(ratatui::widgets::Clear, area);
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
        ui.workspace.edit().directory = Some("/work/grapt".into());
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
            screen.contains("Ctrl+P palette"),
            "missing Ctrl+P palette help label:\n{screen}"
        );
        assert!(
            screen.contains("? shortcuts"),
            "missing minimal footer:\n{screen}"
        );
        ui.workspace.edit().git_branch = Some("main".into());
        let (with_branch, _) = render_screen(&mut ui, 80, 24)?;
        assert!(
            with_branch.contains("/work/grapt on main"),
            "missing git branch in hero:\n{with_branch}"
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
        ui.workspace.edit().directory = Some("/work/grapt".into());
        ui.permissions.edit().policy = Some("Preset: maintainer | effective: inspect".into());
        ui.session.edit().model = Some(ModelRow {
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
            opening.contains("inspect"),
            "footer must show effective preset (inspect), not selected:\n{opening}"
        );
        assert!(
            !opening.contains("maintainer") && !opening.contains("auto"),
            "must not show narrowed-away selected preset or fabricate 'auto':\n{opening}"
        );
        // Unread effective policy must omit the mode chip rather than claiming the selected preset.
        ui.permissions.edit().policy =
            Some("Preset: maintainer selected | effective policy not read back".into());
        let (unread, _) = render_screen(&mut ui, 80, 24)?;
        assert!(
            !unread.contains("maintainer"),
            "unread effective policy must not claim selected preset:\n{unread}"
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
        // Short conversation: hero stays visible at the top and the message sits below it.
        let (short_chat, _) = render_screen(&mut ui, 80, 24)?;
        assert!(
            short_chat.contains("fix the test"),
            "missing user message:\n{short_chat}"
        );
        assert!(
            short_chat.contains("grapt v"),
            "short first message must keep hero above it:\n{short_chat}"
        );
        assert!(
            short_chat.find("grapt v") < short_chat.find("fix the test"),
            "hero must render above the first message:\n{short_chat}"
        );
        // Once the conversation grows taller than the viewport, the hero scrolls off the top.
        let long_slices = (0..30)
            .map(|i| crate::test_support::slice(SliceKind::Text, i, format!("line {i}"), true))
            .collect();
        ui.transcript.update(true, 0, long_slices);
        let (long_chat, _) = render_screen(&mut ui, 80, 24)?;
        assert!(
            long_chat.contains("line 29"),
            "missing latest message:\n{long_chat}"
        );
        assert!(
            !long_chat.contains("grapt v"),
            "hero must scroll away once transcript fills the viewport:\n{long_chat}"
        );
        Ok(())
    }

    #[test]
    fn bypass_mode_paints_red_composer_rules_and_high_context_turns_amber(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut ui = Ui::new(false);
        ui.status = "Connected".into();
        ui.workspace.edit().directory = Some("/code/stateengine".into());
        ui.permissions.edit().bypass_permissions = true;
        ui.session.edit().agents.push(crate::backend::Agent {
            row: grapt_client::SessionSummary {
                id: grapt_client::wire::session_id("ses_test")?,
                title: "Prime".into(),
                parent: None,
                detail: Default::default(),
            },
            status: "running".into(),
            current: true,
            display_name: Some("Prime".into()),
            context: crate::backend::Context {
                used: Some(88_000),
                capacity: Some(100_000),
                error: None,
            },
        });
        let (screen, buffer) = render_screen(&mut ui, 100, 24)?;
        assert!(
            screen.contains("Prime"),
            "footer must show active agent name on bottom-left:\n{screen}"
        );
        assert!(
            screen.contains("88% context"),
            "footer must show context percentage:\n{screen}"
        );
        assert!(
            screen.contains("enter to queue"),
            "busy composer must show right-aligned enter to queue:\n{screen}"
        );
        assert!(
            screen.contains("stateengine"),
            "footer must show project name on bottom-left:\n{screen}"
        );
        assert!(
            screen.contains("bypass"),
            "bypass mode must show bypass label:\n{screen}"
        );
        // Composer top hairline rule turns red in bypass mode.
        let rule_y = ui.layout.composer_area.y;
        assert_eq!(
            buffer[(2, rule_y)].fg,
            ui.palette.bad,
            "composer rule must turn red in bypass mode"
        );
        // Light palette preserves exact spec tokens.
        let light = crate::transcript::palette::Palette::new(true);
        assert_eq!(light.background, Color::Rgb(0xFA, 0xF8, 0xFB));
        assert_eq!(light.accent, Color::Rgb(0xB8, 0x0F, 0x66));
        assert_eq!(light.selection(), Color::Rgb(0xE4, 0xDC, 0xE8));
        assert_eq!(light.amber(), Color::Rgb(0x7A, 0x53, 0x00));
        Ok(())
    }
}
