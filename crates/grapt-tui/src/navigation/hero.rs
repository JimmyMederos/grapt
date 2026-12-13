//! Where the hero sits in the conversation's scroll space. At the start of a
//! Session's history the hero is the first rows above the transcript: it
//! stays above message #1, leaves row by row as the conversation outgrows
//! the viewport, and comes back when the reader scrolls to the top.
//!
//! The transcript reads from one of two edges. From the tail, the hero rows
//! shown follow from how far the transcript is scrolled and how much of the
//! viewport it fills. From the top, `hidden` counts the hero rows above the
//! viewport, and wheel rows are spent on them before the transcript moves.

use crate::transcript::view::Transcript;

/// One frame's measure of the scroll space.
#[derive(Clone, Copy, Debug, Default)]
pub struct Fit {
    /// Hero rows at this viewport's width; zero when there is no hero.
    pub hero: usize,
    /// Transcript rows, counted no further than hero plus viewport.
    pub content: usize,
    pub viewport: usize,
    /// No older history is left to load above the transcript.
    pub start: bool,
}

impl Fit {
    /// Hero and transcript fit together; there is nothing to scroll.
    fn whole(self) -> bool {
        self.hero + self.content <= self.viewport
    }
}

#[derive(Default)]
pub struct Scroll {
    /// Hero rows above the viewport while the transcript reads from its top.
    hidden: usize,
    /// The transcript read from its top when the last frame was painted.
    from_top: bool,
    /// Hero rows the last frame showed.
    shown: usize,
    /// A jump to the beginning is under way and lands on the whole hero.
    reveal: bool,
}

impl Scroll {
    /// The next arrival at the top edge is a jump to the beginning.
    pub fn reveal(&mut self, beginning: bool) {
        self.reveal = beginning;
    }

    /// Reaching the top edge between frames, as a disclosure pinning its
    /// row does, keeps the hero rows already shown; a jump to the
    /// beginning shows them all.
    fn arrive(&mut self, fit: Fit, transcript: &Transcript) {
        if transcript.from_top && !self.from_top {
            self.hidden = if std::mem::take(&mut self.reveal) {
                0
            } else {
                fit.hero.saturating_sub(self.shown)
            };
            self.from_top = true;
        }
    }

    /// The first hero row and how many rows show above the transcript.
    pub fn shown(&mut self, fit: Fit, transcript: &Transcript) -> (usize, usize) {
        self.arrive(fit, transcript);
        let shown = if fit.hero == 0 || (!fit.start && transcript.scrolled()) {
            0
        } else if transcript.from_top {
            if transcript.scroll > 0 {
                0
            } else {
                fit.hero.saturating_sub(self.hidden)
            }
        } else {
            (fit.viewport + transcript.scroll)
                .saturating_sub(fit.content)
                .min(fit.hero)
        };
        let first = if transcript.from_top {
            self.hidden
        } else {
            fit.hero - shown
        };
        (first.min(fit.hero), shown.min(fit.viewport))
    }

    /// The transcript was painted below `shown` hero rows. Reaching its top
    /// edge from the tail during that paint keeps the same rows hidden.
    pub fn painted(&mut self, fit: Fit, shown: usize, transcript: &Transcript) {
        if transcript.from_top && !self.from_top {
            self.hidden = fit.hero.saturating_sub(shown);
        }
        self.from_top = transcript.from_top;
        self.shown = shown;
    }

    /// Spend wheel `rows` (positive is older) on the hero; what is left
    /// moves the transcript. When everything fits, nothing moves at all.
    pub fn spend(&mut self, rows: i64, fit: Fit, transcript: &Transcript) -> i64 {
        if fit.hero == 0 || !fit.start {
            return rows;
        }
        if fit.whole() {
            return 0;
        }
        self.arrive(fit, transcript);
        if !transcript.from_top {
            return rows;
        }
        let amount = rows.unsigned_abs() as usize;
        let moved = if rows > 0 {
            let revealed = amount.saturating_sub(transcript.scroll).min(self.hidden);
            self.hidden -= revealed;
            revealed
        } else if transcript.scroll == 0 {
            let most = (fit.hero + fit.content - fit.viewport).min(fit.hero);
            let hidden = amount.min(most.saturating_sub(self.hidden));
            self.hidden += hidden;
            hidden
        } else {
            0
        };
        let moved = i64::try_from(moved).unwrap_or(i64::MAX);
        if rows > 0 {
            rows - moved
        } else {
            rows + moved
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::{slice, Result};
    use crate::ui::Ui;
    use crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};
    use grapt_client::SliceKind;
    use ratatui::{backend::TestBackend, Terminal};

    /// The hero's first and last rows as this test session shows them.
    const TOP: &str = "grapt v";
    const BOTTOM: &str = "/ commands";

    struct Screen {
        ui: Ui,
        terminal: Terminal<TestBackend>,
    }

    impl Screen {
        fn new() -> Result<Self> {
            let mut ui = Ui::new(false);
            ui.workspace.update(|w| w.move_to(Some("/work/app")));
            let terminal = Terminal::new(TestBackend::new(80, 24))?;
            Ok(Self { ui, terminal })
        }

        fn say(&mut self, count: usize) {
            let rows = (0..count)
                .map(|n| slice(SliceKind::User, n, format!("PROMPT_{n}"), true))
                .collect();
            self.ui.transcript.update(false, 0, rows);
        }

        /// Paint a frame through the presenter's full path; its rows.
        fn rows(&mut self) -> Result<Vec<String>> {
            let ui = &mut self.ui;
            self.terminal.draw(|frame| ui.draw(frame))?;
            let buffer = self.terminal.backend().buffer();
            Ok((0..buffer.area.height)
                .map(|y| {
                    (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect()
                })
                .collect())
        }

        fn wheel(&mut self, kind: MouseEventKind) {
            let event = MouseEvent {
                kind,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            };
            crate::mouse::handle(event, &mut self.ui);
            self.ui.advance_history();
        }
    }

    fn row_of(rows: &[String], text: &str) -> Option<usize> {
        rows.iter().position(|row| row.contains(text))
    }

    /// Hero rows on screen: those above the first prompt, or all of them.
    fn hero_rows(rows: &[String]) -> usize {
        let Some(bottom) = row_of(rows, BOTTOM) else {
            return 0;
        };
        let top = row_of(rows, TOP).unwrap_or(0);
        bottom + 1 - top.min(bottom)
    }

    #[test]
    fn the_wheel_on_an_empty_chat_changes_nothing() -> Result {
        let mut screen = Screen::new()?;
        let before = screen.rows()?;
        assert!(row_of(&before, TOP).is_some(), "{before:#?}");
        for kind in [MouseEventKind::ScrollUp, MouseEventKind::ScrollDown] {
            for _ in 0..4 {
                screen.wheel(kind);
                assert_eq!(screen.rows()?, before, "{kind:?}");
                assert!(!screen.ui.transcript.scrolled());
            }
        }
        screen.say(2);
        let short = screen.rows()?;
        screen.wheel(MouseEventKind::ScrollUp);
        assert_eq!(screen.rows()?, short, "hero and chat fit");
        Ok(())
    }

    #[test]
    fn the_first_message_sits_below_the_whole_hero() -> Result {
        let mut screen = Screen::new()?;
        let empty = screen.rows()?;
        // A wheel touched while the chat was empty leaves nothing behind.
        screen.wheel(MouseEventKind::ScrollUp);
        screen.rows()?;
        screen.say(1);
        let rows = screen.rows()?;
        assert_eq!(row_of(&rows, TOP), row_of(&empty, TOP), "{rows:#?}");
        let (bottom, first) = (row_of(&rows, BOTTOM), row_of(&rows, "PROMPT_0"));
        assert!(bottom.zip(first).is_some_and(|(b, f)| b < f), "{rows:#?}");
        Ok(())
    }

    #[test]
    fn a_growing_conversation_scrolls_the_hero_off_row_by_row() -> Result {
        let mut screen = Screen::new()?;
        let whole = hero_rows(&screen.rows()?);
        let mut last = whole;
        let mut partial = false;
        for count in 1..40 {
            screen.say(count);
            let rows = screen.rows()?;
            let shown = hero_rows(&rows);
            // Each message is two rows: the hero never leaves faster.
            assert!(shown <= last && last - shown <= 2, "{count}: {rows:#?}");
            if let Some(bottom) = row_of(&rows, BOTTOM) {
                assert_eq!(row_of(&rows, "PROMPT_0"), Some(bottom + 2), "{rows:#?}");
            }
            partial |= shown > 0 && shown < whole;
            last = shown;
        }
        assert!(partial, "the hero left whole");
        assert_eq!(last, 0);
        Ok(())
    }

    #[test]
    fn scrolling_back_to_the_top_brings_the_hero_back() -> Result {
        let mut screen = Screen::new()?;
        let whole = hero_rows(&screen.rows()?);
        screen.say(40);
        let mut last = hero_rows(&screen.rows()?);
        assert_eq!(last, 0);
        let step = usize::from(screen.ui.preferences.values.wheel_rows);
        for _ in 0..60 {
            screen.wheel(MouseEventKind::ScrollUp);
            let shown = hero_rows(&screen.rows()?);
            assert!(shown >= last && shown - last <= step, "{last} → {shown}");
            last = shown;
        }
        let rows = screen.rows()?;
        assert_eq!(last, whole, "{rows:#?}");
        assert!(row_of(&rows, BOTTOM) < row_of(&rows, "PROMPT_0"));
        // And down again, the hero leaves the way it came.
        screen.wheel(MouseEventKind::ScrollDown);
        let shown = hero_rows(&screen.rows()?);
        assert!(shown < whole && whole - shown <= step, "{shown}");
        Ok(())
    }
}
