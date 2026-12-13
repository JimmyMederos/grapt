//! Sheet 8 `?` Shortcuts pop-up anchored directly above the prompt box,
//! populated from Grapt's real keybindings and dimmed over the conversation.
use crate::{actions::Action, keybindings::Bindings, transcript::palette::Palette};
use crossterm::event::{KeyCode, KeyEvent};
use grapt_client::cells::{cells, cut};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph},
    Frame,
};

#[derive(Default)]
pub struct Pane;

struct ShortcutGroups {
    prompt: Vec<(String, &'static str)>,
    convo: Vec<(String, &'static str)>,
    agents: Vec<(&'static str, &'static str)>,
}

impl Pane {
    /// Any dismiss key closes the shortcuts pop-up.
    pub fn key(&mut self, key: KeyEvent) -> bool {
        matches!(
            key.code,
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('?' | 'q')
        )
    }

    pub fn draw(
        &self,
        frame: &mut Frame<'_>,
        conversation: Rect,
        composer_area: Rect,
        bindings: &Bindings,
        p: Palette,
    ) {
        if composer_area.width < 24 || composer_area.y < 6 {
            return;
        }
        dim_area(frame.buffer_mut(), conversation);
        let two_col = composer_area.width >= 66;
        let body_rows = if two_col { 13u16 } else { 16u16 };
        let popup_h = (body_rows + 2).min(composer_area.y);
        if popup_h < 6 {
            return;
        }
        let popup = Rect::new(
            composer_area.x.saturating_add(1),
            composer_area.y.saturating_sub(popup_h),
            composer_area.width.saturating_sub(2),
            popup_h,
        );
        let panel_style = p.normal().bg(p.panel);
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(p.rule()).bg(p.panel))
            .style(panel_style);
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        if inner.width < 12 || inner.height < 4 {
            return;
        }

        let groups = build_groups(bindings);
        let mut lines = vec![title_line(usize::from(inner.width), p)];
        if two_col {
            append_two_col(&mut lines, &groups, usize::from(inner.width) / 2, p);
        } else {
            append_single_col(&mut lines, &groups, p);
        }
        lines.truncate(usize::from(inner.height));
        frame.render_widget(Paragraph::new(lines).style(panel_style), inner);
    }
}

fn build_groups(bindings: &Bindings) -> ShortcutGroups {
    let palette_key = bindings
        .shortcut(Action::Palette)
        .unwrap_or_else(|| "ctrl+p".into())
        .to_lowercase();
    let models_key = bindings
        .shortcut(Action::Models)
        .unwrap_or_else(|| "/models".into())
        .to_lowercase();
    let editor_key = bindings
        .shortcut(Action::Editor)
        .unwrap_or_else(|| "ctrl+g".into())
        .to_lowercase();
    ShortcutGroups {
        prompt: vec![
            ("enter".into(), "send"),
            ("shift+enter".into(), "new line"),
            ("/".into(), "commands"),
            ("@".into(), "add files"),
            ("ctrl+v".into(), "paste image"),
            ("↑ ↓".into(), "past messages"),
            (editor_key, "external editor"),
        ],
        convo: vec![
            ("ctrl+o".into(), "show more / preview"),
            ("esc".into(), "stop / steer"),
            (models_key, "model"),
            ("shift+tab".into(), "approval mode"),
            (palette_key, "palette"),
            ("ctrl+r".into(), "search history"),
            ("f8".into(), "toggle details"),
        ],
        agents: vec![
            ("alt+↓", "all agents"),
            ("alt+← →", "switch agent"),
            ("x", "stop helper (in list)"),
        ],
    }
}

fn title_line(w: usize, p: Palette) -> Line<'static> {
    let panel = p.normal().bg(p.panel);
    let right = "esc close";
    let pad = w.saturating_sub(1 + cells("Shortcuts") + cells(right) + 1);
    Line::from(vec![
        Span::styled(" ", panel),
        Span::styled("Shortcuts", panel.fg(p.text).add_modifier(Modifier::BOLD)),
        Span::styled(" ".repeat(pad), panel),
        Span::styled(right, panel.fg(p.muted)),
    ])
}

fn append_two_col(
    lines: &mut Vec<Line<'static>>,
    groups: &ShortcutGroups,
    col_w: usize,
    p: Palette,
) {
    let panel = p.normal().bg(p.panel);
    let key_s = panel.fg(p.text).add_modifier(Modifier::BOLD);
    let desc_s = panel.fg(p.muted);
    let grp_s = panel.fg(p.muted).add_modifier(Modifier::BOLD);

    lines.push(two_col_row(
        vec![Span::styled(" Prompt", grp_s)],
        vec![Span::styled("Conversation", grp_s)],
        col_w,
        panel,
    ));
    for i in 0..groups.prompt.len().max(groups.convo.len()) {
        let left = groups
            .prompt
            .get(i)
            .map(|(k, d)| kv_spans(" ", k, d, 13, (key_s, desc_s, panel)))
            .unwrap_or_default();
        let right = groups
            .convo
            .get(i)
            .map(|(k, d)| kv_spans("", k, d, 13, (key_s, desc_s, panel)))
            .unwrap_or_default();
        lines.push(two_col_row(left, right, col_w, panel));
    }
    lines.push(Line::styled("", panel));
    lines.push(Line::from(vec![Span::styled(" Agents", grp_s)]));
    lines.push(two_col_row(
        kv_spans(
            " ",
            groups.agents[0].0,
            groups.agents[0].1,
            13,
            (key_s, desc_s, panel),
        ),
        kv_spans(
            "",
            groups.agents[1].0,
            groups.agents[1].1,
            13,
            (key_s, desc_s, panel),
        ),
        col_w,
        panel,
    ));
    lines.push(Line::from(kv_spans(
        " ",
        groups.agents[2].0,
        groups.agents[2].1,
        13,
        (key_s, desc_s, panel),
    )));
}

fn append_single_col(lines: &mut Vec<Line<'static>>, groups: &ShortcutGroups, p: Palette) {
    let panel = p.normal().bg(p.panel);
    let key_s = panel.fg(p.text).add_modifier(Modifier::BOLD);
    let desc_s = panel.fg(p.muted);
    let grp_s = panel.fg(p.muted).add_modifier(Modifier::BOLD);

    lines.push(Line::from(vec![Span::styled(" Prompt", grp_s)]));
    for (k, d) in groups.prompt.iter().take(5) {
        lines.push(Line::from(kv_spans(" ", k, d, 12, (key_s, desc_s, panel))));
    }
    lines.push(Line::from(vec![Span::styled(" Conversation", grp_s)]));
    for (k, d) in groups.convo.iter().take(5) {
        lines.push(Line::from(kv_spans(" ", k, d, 12, (key_s, desc_s, panel))));
    }
    lines.push(Line::from(vec![Span::styled(" Agents", grp_s)]));
    for (k, d) in &groups.agents {
        lines.push(Line::from(kv_spans(" ", k, d, 12, (key_s, desc_s, panel))));
    }
}

fn kv_spans(
    indent: &str,
    key: &str,
    desc: &str,
    key_col: usize,
    styles: (Style, Style, Style),
) -> Vec<Span<'static>> {
    let (key_style, desc_style, panel_style) = styles;
    let key_fit = cut(key, key_col);
    let pad = key_col.saturating_sub(cells(&key_fit)).max(1);
    vec![
        Span::styled(indent.to_owned(), panel_style),
        Span::styled(key_fit, key_style),
        Span::styled(" ".repeat(pad), panel_style),
        Span::styled(desc.to_owned(), desc_style),
    ]
}

fn two_col_row(
    mut left: Vec<Span<'static>>,
    right: Vec<Span<'static>>,
    col_w: usize,
    panel_style: Style,
) -> Line<'static> {
    let left_w: usize = left.iter().map(|s| cells(s.content.as_ref())).sum();
    let pad = col_w.saturating_sub(left_w).max(1);
    left.push(Span::styled(" ".repeat(pad), panel_style));
    left.extend(right);
    Line::from(left)
}

fn dim_area(buf: &mut Buffer, area: Rect) {
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_style(cell.style().add_modifier(Modifier::DIM));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    fn render_screen(
        ui: &mut crate::ui::Ui,
        width: u16,
        height: u16,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let mut terminal = Terminal::new(TestBackend::new(width, height))?;
        terminal.draw(|frame| ui.draw(frame))?;
        let buf = terminal.backend().buffer();
        Ok((0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n"))
    }

    #[test]
    fn shortcuts_popup_renders_real_groups_and_survives_narrow_widths(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut ui = crate::ui::Ui::new(false);
        ui.modal = Some(crate::ui::ActiveModal::Shortcuts(Pane));
        let wide = render_screen(&mut ui, 90, 26)?;
        assert!(wide.contains("Shortcuts"));
        assert!(wide.contains("Prompt"));
        assert!(wide.contains("Conversation"));
        assert!(wide.contains("Agents"));
        assert!(wide.contains("alt+↓"));

        // Narrow width switches cleanly to single-column without panicking.
        let narrow = render_screen(&mut ui, 44, 24)?;
        assert!(narrow.contains("Shortcuts"));
        let _ = render_screen(&mut ui, 12, 8)?;
        Ok(())
    }

    #[test]
    fn sheet9_narrow_breakpoints_drop_logo_project_and_context_word(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut ui = crate::ui::Ui::new(false);
        ui.workspace.edit().directory = Some("/code/stateengine".into());
        ui.permissions.edit().policy = Some("Preset: default | effective: maintainer".into());
        let w80 = render_screen(&mut ui, 84, 22)?;
        assert!(w80.contains("Ctrl+P"));
        assert!(w80.contains("stateengine"));

        let w56 = render_screen(&mut ui, 56, 22)?;
        assert!(w56.contains("@ files"));
        assert!(!w56.contains("Ctrl+P"));

        let w40 = render_screen(&mut ui, 40, 22)?;
        assert!(w40.contains("grapt v"));
        assert!(!w40.contains("stateengine"));
        Ok(())
    }
}
