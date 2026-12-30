//! Where the last full frame put each region. The stream repaint reuses
//! these rects without laying the screen out again, and mouse input hit
//! tests against them, so each is only ever set from one frame's layout.

use ratatui::layout::{Position, Rect};
use std::time::Duration;

#[derive(Default)]
pub struct Layout {
    /// The activity row above the composer.
    pub activity_area: Rect,
    /// The whole conversation band, helper header included.
    pub(super) conversation_area: Rect,
    pub composer_area: Rect,
    /// The painted transcript, below any hero; empty while a seat view
    /// hides the local transcript, so nothing there takes clicks.
    pub transcript_area: Rect,
    /// The transcript's whole viewport, hero included.
    pub(super) transcript_viewport: Rect,
    pub(super) footer_area: Rect,
    pub(crate) scrollbar_area: Rect,
    /// A scrollbar drag in progress.
    pub(crate) scrollbar_grab: Option<Grab>,
    /// Where the draft's rows were painted, and the first wrapped row shown.
    pub(crate) composer_text: Rect,
    pub(crate) composer_top: usize,
    /// The draft positions before and after the cell a held left press
    /// began on.
    pub(crate) composer_grab: Option<[(usize, usize); 2]>,
}

impl Layout {
    /// Adopt the regions one frame's layout carved.
    pub(super) fn settle_regions(&mut self, regions: &crate::composer::Regions) {
        self.conversation_area = regions.transcript;
        self.activity_area = regions.activity;
        self.composer_area = regions.composer;
        self.footer_area = regions.footer;
    }

    /// Adopt the transcript viewport carved from `conversation`; its
    /// scrollbar runs down the conversation's right edge, as tall as the
    /// transcript.
    pub(super) fn frame_conversation(&mut self, conversation: Rect, transcript: Rect) {
        self.transcript_viewport = transcript;
        self.scrollbar_area = Rect::new(
            conversation.right().saturating_sub(1),
            conversation.y,
            u16::from(conversation.width > 0),
            transcript.height,
        );
    }

    /// Adopt where the draft's rows are painted in `composer`, below
    /// `images` attachment rows, scrolled to keep `cursor_row` in view.
    pub(super) fn frame_composer(&mut self, composer: Rect, images: usize, cursor_row: usize) {
        self.composer_text = crate::composer::text_area(composer, images);
        self.composer_top = crate::composer::first_row(cursor_row, self.composer_text.height);
    }

    /// A seat view covers the local transcript, which then takes no clicks.
    pub(super) fn hide_transcript(&mut self) {
        self.transcript_area = Rect::default();
    }

    /// The conversation above the composer, which a pane drawn over the
    /// transcript dims.
    pub(super) fn above_composer(&self) -> Rect {
        Rect {
            height: self
                .composer_area
                .y
                .saturating_sub(self.conversation_area.y),
            ..self.conversation_area
        }
    }
}

/// A scrollbar drag in progress: the thumb held at an offset, or an arrow
/// stepping the transcript while it is held.
pub(crate) enum Grab {
    Thumb {
        area: Rect,
        offset: u16,
    },
    Step {
        area: Rect,
        point: Position,
        rows: i64,
        next: Option<Duration>,
    },
}

impl super::Ui {
    /// Nothing drawn is still where it was: a press waits for the next frame.
    pub(crate) fn unpainted(&mut self) {
        self.transcript.invalidate_hits();
        self.forms.unpainted();
    }

    /// End every mouse drag: the scrollbar's, the draft's, and the
    /// transcript's own.
    pub(crate) fn cancel_mouse(&mut self) {
        self.layout.scrollbar_grab = None;
        self.layout.composer_grab = None;
        self.transcript.end_scrollbar_drag();
    }
}
