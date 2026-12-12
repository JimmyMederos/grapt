//! A pink left rail keeps human input distinct without painting a heavy box.
use crate::transcript::{markdown, palette::Palette};
use grapt_client::{cells, SliceKind};
use ratatui::text::{Line, Span};

pub(super) fn is_prompt(kind: SliceKind) -> bool {
    matches!(
        kind,
        SliceKind::User | SliceKind::Automated | SliceKind::SeatStartup
    )
}

fn rail(line: Line<'static>, width: u16, p: Palette) -> Line<'static> {
    if width < 4 {
        return line;
    }
    let mut spans = vec![Span::styled("▎ ", p.normal().fg(p.accent))];
    let style = line.style;
    spans.extend(line.spans.into_iter().map(|mut span| {
        span.style = style.patch(span.style);
        span
    }));
    Line::from(spans)
}

pub(super) fn rows(kind: SliceKind, text: &str, width: u16, p: Palette) -> Vec<Line<'static>> {
    if width == 0 {
        return vec![Line::default()];
    }
    let title = match kind {
        SliceKind::Automated => Some("Automated prompt · F8 collapse"),
        SliceKind::SeatStartup => Some("Seat startup prompt · F8 collapse"),
        _ => None,
    };
    let mut body = Vec::new();
    if let Some(title) = title {
        body.push(Line::styled(title.to_owned(), p.normal().fg(p.muted)));
    }
    let mut out = Vec::new();
    let wrap_w = if width >= 4 { width - 2 } else { width };
    for raw in text.split('\n') {
        let trimmed = raw.trim();
        if let Some(label) = trimmed
            .strip_prefix("[Image:")
            .and_then(|s| s.strip_suffix(']'))
            .or_else(|| {
                trimmed
                    .strip_prefix("[Image ")
                    .and_then(|s| s.strip_suffix(']'))
            })
        {
            if !body.is_empty() {
                let wrapped = markdown::wrap(std::mem::take(&mut body), wrap_w);
                out.extend(wrapped.into_iter().map(|line| rail(line, width, p)));
            }
            let chip_bg = p.code_tint();
            let clean = markdown::literal(label.trim());
            let fit_label = cells::cut(&clean, usize::from(wrap_w.saturating_sub(6)));
            out.push(Line::from(vec![
                Span::styled("  ", p.normal()),
                Span::styled(" ▣ ", p.normal().bg(chip_bg).fg(p.slate())),
                Span::styled(fit_label, p.normal().bg(chip_bg).fg(p.slate())),
                Span::styled(" ", p.normal().bg(chip_bg)),
            ]));
            continue;
        }
        body.push(Line::styled(markdown::literal(raw), p.normal()));
    }
    if !body.is_empty() {
        let wrapped = markdown::wrap(body, wrap_w);
        out.extend(wrapped.into_iter().map(|line| rail(line, width, p)));
    }
    out
}

pub(super) fn notice(title: &str, width: u16, p: Palette) -> Line<'static> {
    let text = cells::cut(
        title,
        usize::from(if width >= 4 { width - 2 } else { width }),
    );
    rail(Line::styled(text, p.normal().fg(p.muted)), width, p)
}

#[cfg(test)]
mod tests;
