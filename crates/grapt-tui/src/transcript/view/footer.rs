use super::*;
use crate::transcript::turn_footer::{self, Chip, Offers};

/// One reply's text as the assistant wrote it, for the clipboard.
#[derive(Debug, PartialEq, Eq)]
pub struct Reply {
    pub text: String,
    pub missing: Option<Missing>,
}

/// Why a reply's text is not all of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missing {
    /// This many bytes were cut to bound the view; nothing here has them.
    Cut(usize),
    /// It starts on an earlier page, which scrolling up loads.
    Earlier,
}

/// The rows of the newest reply in `rows` with any text, finished or still
/// arriving, and the row before it when that is loaded.
pub fn last_reply_rows(rows: &[SharedSlice]) -> &[SharedSlice] {
    let Some(last) = rows.iter().rposition(speaks) else {
        return &[];
    };
    let rows = &rows[..=last];
    &rows[reply_start(rows.iter()).map_or(0, |start| start - 1)..]
}

impl Reply {
    /// The newest reply in `rows` with any text.
    pub fn last_in<'a>(
        rows: impl DoubleEndedIterator<Item = &'a SharedSlice> + ExactSizeIterator + Clone,
    ) -> Option<Self> {
        let last = rows.clone().rposition(speaks)?;
        Self::ending(rows.take(last + 1))
    }

    /// All the text of the reply that ends with `rows`. Tool calls between
    /// its paragraphs are not part of it.
    fn ending<'a>(
        rows: impl DoubleEndedIterator<Item = &'a SharedSlice> + ExactSizeIterator + Clone,
    ) -> Option<Self> {
        let start = reply_start(rows.clone());
        let texts = || {
            rows.clone()
                .skip(start.unwrap_or(0))
                .filter(|slice| speaks(slice))
        };
        let text = texts()
            .map(|slice| slice.text.trim_matches('\n'))
            .collect::<Vec<_>>()
            .join("\n\n");
        let cut: usize = texts().map(|slice| slice.truncated_bytes).sum();
        (!text.is_empty()).then_some(Self {
            text,
            missing: match (cut, start) {
                (0, Some(_)) => None,
                (0, None) => Some(Missing::Earlier),
                (cut, _) => Some(Missing::Cut(cut)),
            },
        })
    }
}

fn speaks(slice: &SharedSlice) -> bool {
    slice.kind == SliceKind::Text && !slice.text.trim().is_empty()
}

/// The first row after the prompt or footer that comes before the reply
/// ending with `rows`; `None` when neither is loaded.
fn reply_start<'a>(
    mut rows: impl DoubleEndedIterator<Item = &'a SharedSlice> + ExactSizeIterator,
) -> Option<usize> {
    rows.rposition(|slice| match slice.kind {
        SliceKind::AssistantFooter | SliceKind::SeatStartup => true,
        // Mail reaches a turn already under way.
        SliceKind::User | SliceKind::Automated => disclosure::envelope(slice).is_none(),
        _ => false,
    })
    .map(|before| before + 1)
}

/// What choosing a chip under a reply asks the UI for.
pub(super) enum Asked {
    /// The usage behind the reply's cached share.
    Usage(Box<grapt_client::wire::AssistantFooter>),
    /// The reply itself, on the clipboard.
    Copy(Reply),
}

impl Transcript {
    /// The newest reply on the loaded page with any text.
    pub fn last_reply(&self) -> Option<Reply> {
        Reply::last_in(self.cells.iter().map(|cell| &cell.slice))
    }

    fn reply_before(&self, end: usize) -> Option<Reply> {
        Reply::ending(self.cells[..end].iter().map(|cell| &cell.slice))
    }

    fn footer_offers(&self, index: usize) -> Offers {
        let before = self.cells[..index].iter().map(|cell| &cell.slice);
        let start = reply_start(before.clone()).unwrap_or(0);
        Offers {
            copy: before.skip(start).any(speaks),
            focused: match self.tool_focus {
                Some(disclosure::Focus::Footer(at, chip)) if at == index => Some(chip),
                _ => None,
            },
        }
    }

    /// The footer rows of cell `index`, and where its chips sit.
    pub(super) fn footer_rows(
        &self,
        index: usize,
        width: u16,
        palette: Palette,
    ) -> (Vec<Line<'static>>, turn_footer::Chips) {
        let Some(footer) = self.cells[index].slice.footer.as_deref() else {
            return Default::default();
        };
        turn_footer::painted(footer, width, palette, self.footer_offers(index))
    }

    /// Act on a chosen chip: hold what it asks for until the UI takes it.
    pub(super) fn choose_chip(&mut self, index: usize, chip: Chip) {
        match chip {
            Chip::Copy => self.asked = self.reply_before(index).map(Asked::Copy),
            Chip::Cached => {
                self.asked = self
                    .cells
                    .get(index)
                    .and_then(|cell| cell.slice.footer.clone())
                    .map(Asked::Usage);
            }
        }
    }

    /// The reply whose copy chip was just chosen, once.
    pub fn take_copied_reply(&mut self) -> Option<Reply> {
        match self
            .asked
            .take_if(|asked| matches!(asked, Asked::Copy(_)))?
        {
            Asked::Copy(reply) => Some(reply),
            Asked::Usage(_) => None,
        }
    }

    /// The reply whose cached share was just chosen, once.
    pub fn take_opened_reply(&mut self) -> Option<Box<grapt_client::wire::AssistantFooter>> {
        match self
            .asked
            .take_if(|asked| matches!(asked, Asked::Usage(_)))?
        {
            Asked::Usage(footer) => Some(footer),
            Asked::Copy(_) => None,
        }
    }

    pub(super) fn footer(&mut self, index: usize, width: u16, palette: Palette) -> bool {
        if self.cells[index].slice.kind != SliceKind::AssistantFooter {
            return false;
        }
        self.paint_epoch = self.paint_epoch.saturating_add(1);
        let rows = self.footer_rows(index, width, palette).0;
        let epochs = vec![self.paint_epoch; rows.len()];
        self.cells[index].height = Some((width, rows.len()));
        self.cells[index].cache = Some(CachedOutput {
            width,
            theme: palette.light,
            rendered: rows,
            row_epochs: epochs,
            source_end: 0,
            markdown: None,
        });
        self.remember_cache(index);
        true
    }
}

#[cfg(test)]
mod tests;
