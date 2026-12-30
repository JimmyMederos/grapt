//! A transcript drag held past the top or bottom edge scrolls the text under
//! it, so one drag can select more than a screen.
use super::Selection;
use crate::transcript::{
    palette::Palette,
    view::{RowId, Transcript},
};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
};
use std::time::Duration;

/// How often a held drag scrolls, and the most rows it moves at once.
pub(crate) const STEP: Duration = Duration::from_millis(50);
const FASTEST: u16 = 6;

type End = (RowId, u16);

/// Both ends of a selection that has scrolled, kept by the rows they name.
pub(super) struct Reach {
    anchor: End,
    end: End,
    pub(super) text: Option<String>,
}

/// The rows on screen when a step was made, and which way it went.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Shown {
    older: bool,
    area: Rect,
    ends: Option<(RowId, RowId)>,
    revision: u64,
}

impl Shown {
    fn now(rows: i64, area: Rect, transcript: &Transcript) -> Self {
        Self {
            older: rows > 0,
            area,
            ends: transcript
                .row_at(area.y)
                .zip(transcript.row_at(area.bottom())),
            revision: transcript.revision(),
        }
    }
}

impl Reach {
    fn ordered(&self) -> (End, End) {
        if self.anchor <= self.end {
            (self.anchor, self.end)
        } else {
            (self.end, self.anchor)
        }
    }
}

impl Selection {
    /// Whether a drag still under way has scrolled past its first screen.
    pub fn reaching(&self) -> bool {
        self.pressed && self.reach.is_some()
    }

    /// Whether the pointer is held past an edge with more text to reach. At
    /// the end of the loaded page this rests until the pointer turns round or
    /// the text changes.
    pub fn pulling(&self, area: Rect, transcript: &Transcript) -> bool {
        let rows = self.pull(area);
        rows != 0 && self.stepped != Some(Shown::now(rows, area, transcript))
    }

    /// The rows one step scrolls: positive toward older text, faster the
    /// farther the pointer is past the edge. A transcript touching the top of
    /// the screen has nothing above it, so its first row is that edge.
    fn pull(&self, area: Rect) -> i64 {
        if area.is_empty() {
            return 0;
        }
        let Some(anchor) = self.anchor.filter(|_| self.pressed && self.dragged) else {
            return 0;
        };
        let y = self.pointer.y;
        let rows = |past: u16| i64::from(past.saturating_add(1).min(FASTEST));
        if y < area.y {
            rows(area.y - y)
        } else if y == 0 && (anchor.y > 0 || self.reach.is_some()) {
            rows(1)
        } else if y >= area.bottom() {
            -rows((y - area.bottom()).saturating_add(1))
        } else {
            0
        }
    }

    /// One step of a held drag, when one is due: the rows to scroll by.
    pub fn step(&mut self, area: Rect, transcript: &Transcript, now: Duration) -> Option<i64> {
        let rows = self.pull(area);
        let shown = Shown::now(rows, area, transcript);
        if rows == 0 || now < self.next || self.stepped == Some(shown) {
            return None;
        }
        self.stepped = Some(shown);
        self.next = now.saturating_add(STEP);
        if self.reach.is_none() {
            // Nothing has been painted since the press, so the anchor's
            // screen row still names the text pressed.
            let anchor = self.anchor?;
            let held = self.canvas.as_ref()?.area;
            self.reach = Some(Reach {
                anchor: (
                    transcript.row_at(anchor.y)?,
                    anchor.x.saturating_sub(held.x),
                ),
                end: under(self.pointer, area, transcript)?,
                text: None,
            });
        }
        Some(rows)
    }

    /// End a drag that scrolled, with everything between its two ends.
    pub fn finish_reach(
        &mut self,
        point: Position,
        area: Rect,
        transcript: &mut Transcript,
    ) -> Option<String> {
        self.pressed = false;
        let reach = self.reach.as_mut()?;
        if let Some(end) = under(point, area, transcript) {
            reach.end = end;
        }
        let (first, last) = reach.ordered();
        reach.text = transcript.text_between(first, last);
        reach.text.clone()
    }

    /// Mark the rows on screen that a scrolled selection covers.
    pub(super) fn paint_reach(
        &mut self,
        target: &mut Buffer,
        area: Rect,
        transcript: &Transcript,
        palette: Palette,
    ) {
        let Some(reach) = &mut self.reach else {
            return;
        };
        if self.pressed {
            if let Some(end) = under(self.pointer, area, transcript) {
                reach.end = end;
            }
        }
        let (first, last) = reach.ordered();
        if !transcript.holds(first.0) || !transcript.holds(last.0) {
            self.clear();
            return;
        }
        for (y, row) in transcript.shown_rows() {
            if y >= area.bottom() || row < first.0 || row > last.0 {
                continue;
            }
            let start = if row == first.0 { first.1 } else { 0 };
            let end = if row == last.0 {
                last.1.saturating_add(1)
            } else {
                area.width
            };
            let line = Rect {
                y,
                height: 1,
                ..area
            }
            .intersection(target.area);
            super::mark(target, line, (start, end), palette);
        }
    }
}

/// The row and column under `point`, or the nearest ones on screen. Past the
/// bottom the whole last row is covered; past the top, the whole first.
fn under(point: Position, area: Rect, transcript: &Transcript) -> Option<End> {
    let right = area.width.saturating_sub(1);
    let column = if point.y < area.y {
        0
    } else if point.y >= area.bottom() {
        right
    } else {
        point.x.saturating_sub(area.x).min(right)
    };
    Some((transcript.row_at(point.y)?, column))
}
