use super::*;
use crate::transcript::markdown::literal;
use ratatui::{
    layout::{Constraint, Layout},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};

pub(super) fn draw(connect: &mut Connect, frame: &mut Frame<'_>, area: Rect, palette: Palette) {
    let entries = connect.entries();
    let total = connect.usable_count();
    let Some(pane) = &mut connect.pane else {
        return;
    };
    frame.render_widget(Clear, area);
    let panel = palette.normal().bg(palette.panel);
    let title = pane
        .provider
        .as_ref()
        .map(|p| format!("Connect {}", literal(p.name().get().as_str())))
        .unwrap_or_else(|| "Connect a provider".into());
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(panel.fg(palette.faint()))
        .title(title)
        .style(panel);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let footer = match &pane.screen {
        Screen::Providers if pane.input.is_empty() => {
            "Type to search · ↑↓ choose · Enter continue · Esc back/cancel"
        }
        Screen::Providers => {
            "Type to search · Ctrl+U clear · ↑↓ choose · Enter continue · Esc back/cancel"
        }
        Screen::Key | Screen::Gateway(_) => "↑↓ switch field · Enter save · Esc back/cancel",
        _ => "↑↓ choose · Enter continue · Esc back/cancel",
    };
    let mut lines = Vec::new();
    let mut options = Vec::new();
    let body = if matches!(pane.screen, Screen::Providers) && inner.height >= 7 {
        let chunks = Layout::vertical([Constraint::Length(3), Constraint::Min(1)]).split(inner);
        draw_provider_search_bar(pane, entries.len(), total, frame, chunks[0], palette, panel);
        draw_provider_options(pane, &connect.providers, entries, &mut lines, &mut options);
        chunks[1]
    } else {
        draw_screen(
            pane,
            &connect.providers,
            entries,
            inner.width,
            (palette, panel),
            (&mut lines, &mut options),
        );
        inner
    };
    let reserved = 2 + usize::from(!pane.notice.is_empty());
    let options_height = usize::from(body.height)
        .saturating_sub(reserved)
        .saturating_sub(lines.len())
        .max(1);
    pane.page = options_height;
    if pane.selected < pane.offset {
        pane.offset = pane.selected;
    }
    if pane.selected >= pane.offset + options_height {
        pane.offset = pane
            .selected
            .saturating_add(1)
            .saturating_sub(options_height);
    }
    for (index, option) in options
        .into_iter()
        .enumerate()
        .skip(pane.offset)
        .take(options_height)
    {
        lines.push(option_row(
            &option,
            index == pane.selected,
            body.width,
            palette,
        ));
    }
    if matches!(pane.screen, Screen::Key | Screen::Gateway(_)) {
        draw_scrollable_form(frame, body, lines, &pane.notice, footer, palette, panel);
    } else {
        lines.push(Line::from(""));
        if !pane.notice.is_empty() {
            lines.push(
                Line::from(literal(&pane.notice).into_owned()).style(panel.fg(palette.accent)),
            );
        }
        lines.push(Line::from(footer).style(panel.fg(palette.muted)));
        frame.render_widget(
            Paragraph::new(lines)
                .style(panel)
                .wrap(Wrap { trim: false }),
            body,
        );
    }
    pane.link = match &pane.screen {
        Screen::Attempt(attempt) => {
            link_row(frame.buffer_mut(), body, &shown_link(attempt, body.width))
        }
        _ => None,
    };
}

/// Render a key or gateway form so the focused field (`› …`) and its value
/// stay scrolled into view even in compact terminals (e.g. 45×10), while
/// pinning notices and navigation hints at the bottom of the pane.
fn draw_scrollable_form(
    frame: &mut Frame<'_>,
    body: Rect,
    lines: Vec<Line<'static>>,
    notice: &str,
    footer: &'static str,
    palette: Palette,
    panel: ratatui::style::Style,
) {
    if body.width == 0 || body.height == 0 {
        return;
    }
    let width = usize::from(body.width);
    let mut bottom_rows = Vec::new();
    if !notice.is_empty() {
        for piece in wrap_text(&literal(notice), width) {
            bottom_rows.push(Line::from(piece).style(panel.fg(palette.accent)));
        }
    }
    for piece in wrap_text(footer, width) {
        bottom_rows.push(Line::from(piece).style(panel.fg(palette.muted)));
    }
    let max_bottom = usize::from(body.height).saturating_sub(1);
    let reserved_bottom = bottom_rows.len().min(max_bottom) as u16;
    let form_height = body.height.saturating_sub(reserved_bottom);
    let chunks = Layout::vertical([
        Constraint::Length(form_height),
        Constraint::Length(reserved_bottom),
    ])
    .split(body);
    let mut wrapped_form = Vec::new();
    let mut focus_range = None;
    for line in &lines {
        let raw: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        let focused = raw.starts_with("› ");
        let start_row = wrapped_form.len();
        for piece in wrap_text(&raw, width) {
            wrapped_form.push(Line::from(piece).style(line.style));
        }
        if focused && focus_range.is_none() {
            focus_range = Some((start_row, wrapped_form.len()));
        }
    }
    let viewport = usize::from(chunks[0].height);
    let scroll = match focus_range {
        Some((start_row, end_row)) if end_row > viewport => {
            end_row.saturating_sub(viewport).min(start_row)
        }
        _ => 0,
    };
    let visible: Vec<Line<'static>> = wrapped_form
        .into_iter()
        .skip(scroll)
        .take(viewport)
        .collect();
    frame.render_widget(Paragraph::new(visible).style(panel), chunks[0]);
    if chunks[1].height > 0 {
        let bottom_visible: Vec<Line<'static>> = bottom_rows
            .into_iter()
            .take(usize::from(chunks[1].height))
            .collect();
        frame.render_widget(Paragraph::new(bottom_visible).style(panel), chunks[1]);
    }
}

/// Wrap `text` into display rows at most `width` terminal cells wide, preferring
/// whitespace breaks while preserving every character of long tokens/values.
pub(super) fn wrap_text(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![String::new()];
    }
    if text.is_empty() {
        return vec![String::new()];
    }
    let mut rows = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        if grapt_client::cells::cells(rest) <= width {
            rows.push(rest.to_owned());
            break;
        }
        let mut cells = 0usize;
        let mut cut = 0usize;
        let mut last_space = None;
        for (idx, ch) in rest.char_indices() {
            let w = grapt_client::cells::cells(&rest[idx..idx + ch.len_utf8()]);
            if cells + w > width {
                break;
            }
            cells += w;
            cut = idx + ch.len_utf8();
            if ch.is_whitespace() {
                last_space = Some((idx, cut));
            }
        }
        if cut == 0 {
            let first = rest.chars().next().map_or(1, char::len_utf8);
            rows.push(rest[..first].to_owned());
            rest = &rest[first..];
        } else if let Some((space_start, space_end)) = last_space.filter(|(s, _)| *s > 0) {
            rows.push(rest[..space_start].to_owned());
            rest = &rest[space_end..];
        } else {
            rows.push(rest[..cut].to_owned());
            rest = rest[cut..].trim_start();
        }
    }
    rows
}

/// The sign-in link as one panel row shows it.
fn shown_link(attempt: &IntegrationOAuthAttemptDto, width: u16) -> String {
    grapt_client::cells::cut(&literal(attempt.url().get().as_str()), usize::from(width))
}

/// The row of `body` the link was painted on. The panel wraps the lines
/// above it, so only the painted cells know where it landed.
fn link_row(buffer: &ratatui::buffer::Buffer, body: Rect, link: &str) -> Option<Rect> {
    if link.is_empty() {
        return None;
    }
    (body.top()..body.bottom())
        .find(|&y| {
            (body.left()..body.right())
                .filter_map(|x| buffer.cell((x, y)).map(|cell| cell.symbol()))
                .collect::<String>()
                .starts_with(link)
        })
        .map(|y| Rect {
            y,
            height: 1,
            ..body
        })
}

fn draw_screen(
    pane: &Pane,
    providers: &[IntegrationInfoDto],
    entries: Vec<usize>,
    width: u16,
    (palette, panel): (Palette, ratatui::style::Style),
    (lines, options): (&mut Vec<Line<'static>>, &mut Vec<String>),
) {
    match &pane.screen {
        Screen::Providers => {
            draw_providers(pane, providers, entries, lines, options, palette, panel)
        }
        Screen::Choices => draw_choices(pane, lines, options),
        Screen::Key => draw_key(pane, lines),
        Screen::Gateway(draft) => draft.draw(lines),
        Screen::Prompt { method, index, .. } => draw_prompt(pane, method, index, lines, options),
        Screen::Attempt(attempt) => draw_attempt(pane, attempt, width, (palette, panel), lines),
        Screen::Rename(_) => {
            lines.push(Line::from("Connection label:"));
            lines.push(Line::from(format!("› {}", literal(&pane.input))));
        }
        Screen::Remove(_) => {
            lines.push(Line::from("Disconnect this saved credential?"));
            lines.push(Line::from("Type disconnect and press Enter to confirm."));
            lines.push(Line::from(format!("› {}", literal(&pane.input))));
        }
    }
}

fn draw_attempt(
    pane: &Pane,
    attempt: &IntegrationOAuthAttemptDto,
    width: u16,
    (palette, panel): (Palette, ratatui::style::Style),
    lines: &mut Vec<Line<'static>>,
) {
    lines.push(Line::from(
        literal(attempt.instructions().get().as_str()).into_owned(),
    ));
    lines.push(Line::from(""));
    lines.push(Line::from(shown_link(attempt, width)).style(panel.fg(palette.accent)));
    lines.push(Line::from(""));
    lines.push(Line::from(
        "Click or Ctrl+O opens browser · Ctrl+Y copies link · Waiting for sign-in…",
    ));
    if *attempt.mode().get() == IntegrationOAuthMode::Code {
        lines.push(Line::from(format!(
            "Authorization code: {}",
            "•".repeat(pane.input.chars().count().min(48))
        )));
        lines.push(Line::from("Paste the code, then Enter"));
    }
}

fn draw_provider_search_bar(
    pane: &Pane,
    matched: usize,
    total: usize,
    frame: &mut Frame<'_>,
    area: Rect,
    palette: Palette,
    panel: ratatui::style::Style,
) {
    let title = if pane.input.is_empty() {
        if total > 0 {
            format!(" Search ({total}) ")
        } else {
            " Search ".into()
        }
    } else {
        format!(" Search ({matched} of {total}) ")
    };
    let input_bg = palette.normal();
    let search_block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(panel.fg(palette.accent))
        .style(input_bg);
    let inner_width = usize::from(search_block.inner(area).width);
    let line = if pane.input.is_empty() {
        Line::from(vec![
            Span::styled("› ", input_bg.fg(palette.accent)),
            Span::styled("█", input_bg.fg(palette.accent)),
            Span::styled(
                grapt_client::cells::cut(
                    " Type to filter providers…",
                    inner_width.saturating_sub(3),
                ),
                input_bg.fg(palette.muted),
            ),
        ])
    } else {
        let query = literal(&pane.input);
        let visible = grapt_client::cells::tail(&query, inner_width.saturating_sub(3));
        Line::from(vec![
            Span::styled("› ", input_bg.fg(palette.accent)),
            Span::styled(visible, input_bg),
            Span::styled("█", input_bg.fg(palette.accent)),
        ])
    };
    frame.render_widget(Paragraph::new(line).block(search_block), area);
}

fn key_header(pane: &Pane) -> String {
    if pane.azure_cli {
        "Azure CLI supplies renewable credentials. Run az login as the service user first.".into()
    } else if pane.google_adc {
        "Use your Google application-default credentials with this Vertex project and location."
            .into()
    } else if pane.aws_chain {
        "Choose an AWS profile, or leave blank for the default credential chain.".into()
    } else if pane.is_vertex() {
        "Paste your service-account JSON key. Grapt checks it before saving.".into()
    } else if pane.api_key_optional() {
        pane.endpoint_provider()
            .and_then(|row| row.local)
            .map_or_else(
                || {
                    "API key is optional for local HTTP servers. Grapt checks it before saving."
                        .into()
                },
                |local| {
                    format!(
                        "Connect to {} (API key optional for local HTTP).",
                        local.name
                    )
                },
            )
    } else {
        "Enter your API key. Grapt checks it before saving.".into()
    }
}

fn draw_key(pane: &Pane, lines: &mut Vec<Line<'static>>) {
    lines.push(Line::from(key_header(pane)));
    if !pane.azure_cli && !pane.google_adc {
        lines.push(Line::from(format!(
            "{}{}: {}",
            if pane.key_field == 0 { "› " } else { "  " },
            if pane.aws_chain {
                "AWS profile (optional)"
            } else if pane.is_vertex() {
                "Service-account JSON"
            } else if pane.api_key_optional() {
                "API key (optional)"
            } else {
                "API key"
            },
            if pane.aws_chain {
                literal(&pane.input)
            } else {
                "•".repeat(pane.input.chars().count().min(48)).into()
            }
        )));
    }
    lines.push(Line::from(format!(
        "{}Label (optional): {}",
        if pane.key_field == 1 { "› " } else { "  " },
        literal(&pane.label)
    )));
    if pane.endpoint_inputs() || pane.databricks() {
        draw_endpoint_fields(pane, lines);
    }
    if pane.azure() {
        draw_fields(
            pane,
            lines,
            [
                (2, "Azure resource endpoint", &pane.endpoint),
                (3, "Catalog model ID", &pane.model),
                (4, "Deployment name", &pane.deployment),
            ],
        );
        lines.push(Line::from(
            "Connect sends a small Responses request to your deployment.",
        ));
    }
    if pane.bedrock() {
        draw_fields(
            pane,
            lines,
            [
                (2, "Endpoint override (optional)", &pane.endpoint),
                (3, "Model ID", &pane.model),
                (4, "Region", &pane.region),
            ],
        );
    }
    if pane.is_cloud() {
        draw_fields(
            pane,
            lines,
            [
                (
                    2,
                    if pane.is_watsonx() {
                        "IBM project ID"
                    } else {
                        "Google Cloud project"
                    },
                    &pane.project,
                ),
                (
                    3,
                    if pane.is_watsonx() {
                        "IBM region"
                    } else {
                        "Location (global or region)"
                    },
                    &pane.location,
                ),
                (
                    4,
                    if pane.is_watsonx() {
                        "Model ID"
                    } else {
                        "Gemini model ID"
                    },
                    &pane.model,
                ),
            ],
        );
    }
}

fn draw_endpoint_fields(pane: &Pane, lines: &mut Vec<Line<'static>>) {
    let base_label: String = if pane.databricks() {
        "Workspace URL".into()
    } else if pane.endpoint.trim().is_empty() {
        pane.endpoint_provider()
            .and_then(|row| row.local)
            .map_or_else(
                || "API base URL".into(),
                |local| format!("API base URL (default {})", local.base),
            )
    } else {
        "API base URL".into()
    };
    draw_fields(
        pane,
        lines,
        [
            (2, base_label.as_str(), &pane.endpoint),
            (3, "Model ID", &pane.model),
            (4, "Context window (tokens)", &pane.context),
        ],
    );
    if pane.custom() {
        draw_fields(
            pane,
            lines,
            [(5, "Protocol (chat, responses or anthropic)", &pane.protocol)],
        );
    }
    if pane.databricks() {
        lines.push(Line::from("Use your HTTPS workspace root URL and model service name. Connecting sends a small test request."));
    } else if let Some(provider) = pane.endpoint_provider() {
        lines.push(Line::from(provider.hint));
        lines.push(Line::from(
            "Connecting sends a small test request before saving.",
        ));
    } else {
        lines.push(Line::from(
            "Use an HTTPS API base or http://127.0.0.1:<port>/v1.",
        ));
        lines.push(Line::from("Leave the model empty to use every listed model that can call tools and return text. Local HTTP servers may leave the key empty. Connecting sends a small test request."));
    }
}

fn draw_fields<const N: usize>(
    pane: &Pane,
    lines: &mut Vec<Line<'static>>,
    fields: [(usize, &str, &String); N],
) {
    for (index, name, value) in fields {
        let prefix = if pane.key_field == index {
            "› "
        } else {
            "  "
        };
        lines.push(Line::from(format!("{prefix}{name}: {}", literal(value))));
    }
}

fn draw_providers(
    pane: &Pane,
    providers: &[IntegrationInfoDto],
    entries: Vec<usize>,
    lines: &mut Vec<Line<'static>>,
    options: &mut Vec<String>,
    palette: Palette,
    panel: ratatui::style::Style,
) {
    let search = if pane.input.is_empty() {
        Line::from(vec![
            Span::styled("Search: ", panel.fg(palette.accent)),
            Span::styled("█", panel.fg(palette.accent)),
            Span::styled(" Type to filter providers…", panel.fg(palette.muted)),
        ])
    } else {
        Line::from(vec![
            Span::styled("Search: ", panel.fg(palette.accent)),
            Span::styled(literal(&pane.input).into_owned(), panel),
            Span::styled("█", panel.fg(palette.accent)),
        ])
    };
    lines.push(search);
    draw_provider_options(pane, providers, entries, lines, options);
}

fn draw_provider_options(
    pane: &Pane,
    providers: &[IntegrationInfoDto],
    entries: Vec<usize>,
    lines: &mut Vec<Line<'static>>,
    options: &mut Vec<String>,
) {
    for index in entries {
        let provider = &providers[index];
        let labels: Vec<_> = provider
            .connections()
            .get()
            .as_slice()
            .iter()
            .map(|c| match c {
                ConnectionInfoDto::Credential(c) => literal(c.label().get().as_str()),
                ConnectionInfoDto::Env(_) => "Connected".into(),
            })
            .collect();
        options.push(format!(
            "{}{}{}",
            if labels.is_empty() { "  " } else { "✓ " },
            literal(provider.name().get().as_str()),
            if labels.is_empty() {
                String::new()
            } else {
                format!(" · {}", labels.join(", "))
            }
        ));
    }
    if options.is_empty() {
        lines.push(Line::from(if pane.input.is_empty() {
            "No providers found. Esc closes; Ctrl+A retries.".into()
        } else {
            format!(
                "No providers match \"{}\". Backspace or Ctrl+U clears the filter.",
                literal(&pane.input)
            )
        }));
    }
}

fn draw_choices(pane: &Pane, lines: &mut Vec<Line<'static>>, options: &mut Vec<String>) {
    *options = pane
        .choices()
        .into_iter()
        .map(|choice| match choice {
            Choice::AzureCli => "Add connection · Microsoft Entra ID (Azure CLI)".into(),
            Choice::GoogleAdc => "Add connection · Google application-default credentials".into(),
            Choice::AwsChain => "Add connection · AWS credential chain".into(),
            Choice::Key(label) => format!("Add connection · {}", literal(&label)),
            Choice::OAuth(method) => literal(method.label().get().as_str()).into_owned(),
            Choice::Rename(_, label) => format!("Rename {}", literal(&label)),
            Choice::Remove(_, label) => format!("Disconnect {}", literal(&label)),
        })
        .collect();
    if options.is_empty() {
        lines.push(Line::from(
            "No connection methods are available. Esc returns to providers.",
        ));
    }
}

fn draw_prompt(
    pane: &Pane,
    method: &IntegrationOAuthMethodDto,
    index: &usize,
    lines: &mut Vec<Line<'static>>,
    options: &mut Vec<String>,
) {
    if let Some(prompt) = method
        .prompts()
        .as_present()
        .and_then(|p| p.as_slice().get(*index))
    {
        match prompt {
            IntegrationPromptDto::Text(t) => {
                lines.push(Line::from(literal(t.message().get().as_str()).into_owned()));
                lines.push(Line::from(format!("› {}", literal(&pane.input))));
            }
            IntegrationPromptDto::Select(s) => {
                lines.push(Line::from(literal(s.message().get().as_str()).into_owned()));
                *options = s
                    .options()
                    .get()
                    .as_slice()
                    .iter()
                    .map(|o| literal(o.label().get().as_str()).into_owned())
                    .collect();
            }
        }
    }
}

fn option_row(option: &str, selected: bool, width: u16, palette: Palette) -> Line<'static> {
    let row_bg = if selected {
        palette.selection()
    } else {
        palette.panel
    };
    let row_base = palette.normal().bg(row_bg);
    let text = grapt_client::cells::cut(option, usize::from(width.saturating_sub(2)));
    let pad = usize::from(width).saturating_sub(2 + grapt_client::cells::cells(&text));
    Line::from(vec![
        Span::styled(
            if selected { "› " } else { "  " },
            row_base.fg(palette.accent),
        ),
        Span::styled(
            text,
            row_base.fg(if selected {
                palette.text
            } else {
                palette.muted
            }),
        ),
        Span::styled(" ".repeat(pad), row_base),
    ])
}
