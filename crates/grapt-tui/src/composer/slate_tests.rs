//! Mentions and prompt chips in the draft are slate in both themes.
use super::*;
use ratatui::{backend::TestBackend, style::Color, Terminal};

type Result = std::result::Result<(), Box<dyn std::error::Error>>;

fn palettes() -> [Palette; 2] {
    [Palette::new(false), Palette::new(true)]
}

fn colour_of(line: &Line<'_>, text: &str) -> Option<Option<Color>> {
    line.spans
        .iter()
        .find(|span| span.content == text)
        .map(|span| span.style.fg)
}

#[test]
fn typed_queries_and_inserted_references_are_slate_but_emails_are_not() {
    for p in palettes() {
        let inserted = ["\"src/a b.rs\"".to_owned(), "lib.rs".to_owned()];
        let line = Line::from(vec![
            Span::styled(
                "read @src and \"src/a b.rs\" or mylib.rs, lib.rs",
                p.normal(),
            ),
            Span::styled(" mail user@example", p.normal()),
        ]);
        let styled = style_mentions(line, p, &inserted);
        assert_eq!(colour_of(&styled, "@src"), Some(Some(p.slate())));
        assert_eq!(colour_of(&styled, "\"src/a b.rs\""), Some(Some(p.slate())));
        assert_eq!(colour_of(&styled, "lib.rs"), Some(Some(p.slate())));
        assert!(styled
            .spans
            .iter()
            .filter(|span| span.style.fg == Some(p.slate()))
            .all(|span| !span.content.contains("mylib") && !span.content.contains('u')));
        assert_eq!(
            styled
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>(),
            "read @src and \"src/a b.rs\" or mylib.rs, lib.rs mail user@example"
        );
    }
}

#[test]
fn the_cursor_cell_keeps_its_own_style_inside_a_query() {
    let p = Palette::new(false);
    let cursor = p.normal().bg(p.accent);
    let line = Line::from(vec![
        Span::styled("@sr", p.normal()),
        Span::styled("c", cursor),
    ]);
    let styled = style_mentions(line, p, &[]);
    assert_eq!(styled.spans[0].style.fg, Some(p.slate()));
    assert_eq!(styled.spans[1].style, cursor);
}

#[test]
fn paste_chip_icon_and_text_are_slate_on_the_code_tint() {
    use crate::paste_fold::{CHIP_CLOSE, CHIP_OPEN};
    for p in palettes() {
        let line = Line::from(Span::styled(
            format!("see {CHIP_OPEN}≡ pasted 12 lines #1{CHIP_CLOSE} please"),
            p.normal(),
        ));
        let styled = style_paste_chips(line, p);
        for text in [" ≡ ", "pasted 12 lines "] {
            let span = styled
                .spans
                .iter()
                .find(|span| span.content == text)
                .map(|span| (span.style.fg, span.style.bg));
            assert_eq!(span, Some((Some(p.slate()), Some(p.code_tint()))), "{text}");
        }
    }
}

#[test]
fn draft_image_chips_are_slate_on_the_code_tint() -> Result {
    for p in palettes() {
        let mut images = crate::images::Images::default();
        let pixels = grapt_image::prepare_rgba(2, 2, vec![255; 16])?;
        images.add(crate::images::prepared("shot.png".into(), pixels)?)?;
        let mut terminal = Terminal::new(TestBackend::new(40, 1))?;
        terminal.draw(|frame| images.paint(frame, frame.area(), p))?;
        let buffer = terminal.backend().buffer();
        let row: String = (0..40).map(|x| buffer[(x, 0)].symbol()).collect();
        let icon = row.find('▣').ok_or("no image chip")?;
        let icon = row[..icon].chars().count() as u16;
        for x in [icon, icon + 2] {
            assert_eq!(buffer[(x, 0)].fg, p.slate());
            assert_eq!(buffer[(x, 0)].bg, p.code_tint());
        }
    }
    Ok(())
}
