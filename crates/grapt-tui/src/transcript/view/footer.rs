use super::*;
use crate::transcript::turn_footer::{self, Chip, Offers};

/// One reply's text as the assistant wrote it, for the clipboard.
#[derive(Debug, PartialEq, Eq)]
pub struct Reply {
    pub text: String,
    /// Whether the text starts where the reply does and nothing in it was cut:
    /// a long history keeps only some of its pages loaded.
    pub whole: bool,
}

/// What choosing a chip under a reply asks the UI for.
pub(super) enum Asked {
    /// The usage behind the reply's cached share.
    Usage(Box<grapt_client::wire::AssistantFooter>),
    /// The reply itself, on the clipboard.
    Copy(Reply),
}

impl Transcript {
    /// The newest reply with any text, finished or still arriving.
    pub fn last_reply(&self) -> Option<Reply> {
        let last = self.cells.iter().rposition(|cell| {
            cell.slice.kind == SliceKind::Text && !cell.slice.text.trim().is_empty()
        })?;
        self.reply_before(last + 1)
    }

    /// All the text of the reply that ends before `end`, however little of it
    /// is on screen. Tool calls between its paragraphs are not part of it.
    fn reply_before(&self, end: usize) -> Option<Reply> {
        let start = self.reply_start(end);
        let texts = || {
            self.cells[start.unwrap_or(0)..end]
                .iter()
                .map(|cell| &cell.slice)
                .filter(|slice| slice.kind == SliceKind::Text && !slice.text.trim().is_empty())
        };
        let text = texts()
            .map(|slice| slice.text.trim_matches('\n'))
            .collect::<Vec<_>>()
            .join("\n\n");
        (!text.is_empty()).then(|| Reply {
            text,
            whole: start.is_some() && texts().all(|slice| slice.truncated_bytes == 0),
        })
    }

    /// The first cell after the prompt or footer that comes before the reply
    /// ending at `end`; `None` when neither is loaded.
    fn reply_start(&self, end: usize) -> Option<usize> {
        self.cells[..end]
            .iter()
            .rposition(|cell| match cell.slice.kind {
                SliceKind::AssistantFooter | SliceKind::SeatStartup => true,
                // Mail reaches a turn already under way.
                SliceKind::User | SliceKind::Automated => {
                    disclosure::envelope(&cell.slice).is_none()
                }
                _ => false,
            })
            .map(|before| before + 1)
    }

    fn footer_offers(&self, index: usize) -> Offers {
        let start = self.reply_start(index).unwrap_or(0);
        Offers {
            copy: self.cells[start..index].iter().any(|cell| {
                cell.slice.kind == SliceKind::Text && !cell.slice.text.trim().is_empty()
            }),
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
