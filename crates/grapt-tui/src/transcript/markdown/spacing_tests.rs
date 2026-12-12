use super::*;

#[test]
fn paragraphs_have_one_gap_without_leading_trailing_or_soft_break_gaps() {
    for light in [false, true] {
        let renderer = Markdown::new();
        let p = Palette::new(light);
        for source in ["First.\n\nSecond.", "\nFirst.\n\n\n\nSecond.\n\n"] {
            let rows = renderer.render(source, 40, p);
            assert_eq!(
                rows.iter().map(ToString::to_string).collect::<Vec<_>>(),
                ["First.", "", "Second."]
            );
            assert_eq!(renderer.height(source, 40), 3);
        }
        assert_eq!(renderer.render("Soft\nbreak.", 40, p).len(), 1);
        assert_eq!(renderer.render("Hard  \nbreak.", 40, p).len(), 2);
        assert_eq!(renderer.render("- First\n- Second\n", 40, p).len(), 2);
        let quoted = renderer.render("> First.\n>\n> Second.", 40, p);
        assert_eq!(quoted.len(), 3);
        assert_eq!(quoted[1].to_string().trim(), "│");
        let loose = renderer.render("- First.\n\n- Second.", 40, p);
        assert_eq!(loose.len(), 3);
        assert_eq!(loose[1].width(), 0);
    }
}

#[test]
fn incremental_separators_survive_appends_and_block_reinterpretation() {
    for source in [
        "First.\n\nSecond.\nMore text.\n\nThird.\n",
        "First.\n\nTitle\n---\n\nAfter title.\n",
        "- First\n- Second\n\nAfter list.\n\nLast.\n",
        "Before.\n\n```text\ncode\n```\n\nAfter.\n",
    ] {
        for width in [1, 8, 40] {
            let renderer = Markdown::new();
            let p = Palette::new(false);
            let mut state = Incremental::default();
            let mut rows = vec![Line::default()];
            let mut end = 0;
            for line in source.split_inclusive('\n') {
                end += line.len();
                state.append(&renderer, &source[..end], width, p, &mut rows);
                assert_eq!(
                    &rows[1..],
                    renderer.render(&source[..end], width, p),
                    "{width} {:?}",
                    &source[..end]
                );
                assert_eq!(renderer.height(&source[..end], width), rows.len() - 1);
            }
        }
    }
}

#[test]
fn formatted_markdown_uses_no_pink_and_renders_tables_callouts_lists_and_paths() {
    let renderer = Markdown::new();
    for light in [false, true] {
        let p = Palette::new(light);
        let md = concat!(
            "# Heading One\n\n",
            "## Heading Two\n\n",
            "### Heading Three\n\n",
            "Inline `code_piece` and ~~strike~~ and https://example.com/a/b?foo=1&bar=2\n\n",
            "- level 1\n  - level 2\n    - level 3\n\n",
            "1. first\n2. second\n\n",
            "- [x] done item\n- [ ] open item\n\n",
            "> [!WARNING]\n> Watch out.\n\n",
            "| Col A | Col B |\n| --- | --- |\n| alpha | beta |\n\n",
            "```rust\nlet x = 42; // comment\n```\n"
        );
        let rows = renderer.render(md, 60, p);
        let joined: Vec<String> = rows.iter().map(ToString::to_string).collect();
        let all = joined.join("\n");
        // Zero pink anywhere in formatted markdown or code.
        for line in &rows {
            for span in &line.spans {
                assert_ne!(
                    span.style.fg,
                    Some(p.accent),
                    "pink leaked into markdown span: {span:?}"
                );
            }
        }
        assert!(all.contains("• level 1"), "{all}");
        assert!(all.contains("◦ level 2"), "{all}");
        assert!(all.contains("▪ level 3"), "{all}");
        assert!(
            all.contains("1. first") && all.contains("2. second"),
            "{all}"
        );
        assert!(
            all.contains("✓ done item") && all.contains("○ open item"),
            "{all}"
        );
        assert!(
            all.contains("Warning") && all.contains("Watch out."),
            "{all}"
        );
        assert!(
            all.contains("Col A") && all.contains("─────") && !all.contains(" │ "),
            "{all}"
        );
        assert!(all.contains(" code_piece "), "{all}");
        // Path wrapping breaks after `/` instead of mid-identifier.
        let wrapped = renderer.render("crates/grapt-tui/src/transcript/view/inline_diff.rs", 28, p);
        let wtext: Vec<String> = wrapped.iter().map(ToString::to_string).collect();
        assert!(
            wtext[0].ends_with('/'),
            "long path should break after '/': {wtext:?}"
        );
    }
}

#[test]
fn minor_headings_are_bold_slate_and_major_headings_stay_text() {
    use ratatui::style::Modifier;
    for light in [false, true] {
        let p = Palette::new(light);
        let rows = Markdown::new().render("# One\n\n## Two\n\n### Three\n\n###### Six", 40, p);
        let style = |text: &str| {
            rows.iter()
                .flat_map(|row| row.spans.iter())
                .find(|span| span.content.contains(text))
                .map(|span| span.style)
        };
        for minor in ["Three", "Six"] {
            let style = style(minor);
            assert_eq!(style.and_then(|s| s.fg), Some(p.slate()), "{minor}");
            assert!(style.is_some_and(|s| s.add_modifier.contains(Modifier::BOLD)));
        }
        assert_eq!(style("One").and_then(|s| s.fg), Some(p.text));
        assert!(style("One").is_some_and(|s| s.add_modifier.contains(Modifier::UNDERLINED)));
        assert_eq!(style("Two").and_then(|s| s.fg), Some(p.text));
    }
}
