//! History cells, transcript view and Markdown render cache:
//! committed source, one draining live tail, and width-keyed visible-cell layout.
//! The cached output key and eviction lifetime follow the pager entry.
mod footer;
use crate::transcript::{
    markdown::{self, Markdown},
    palette::Palette,
};
pub use footer::{last_reply_rows, Missing, Reply};
use grapt_client::{
    projection::{Mark, ToolPhase},
    SharedSlice, Slice, SliceKind,
};
use ratatui::{
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
};
use std::collections::{BTreeSet, VecDeque};

mod agent;
mod anchor;
mod automated;
#[cfg(test)]
mod bounds_tests;
mod compaction;
mod disclosure;
mod image_card;
mod inline_diff;
mod input_blocks;
mod layout;
mod mail;
mod notices;
#[cfg(test)]
mod observe;
mod paint;
mod plan;
mod prose;
mod raster;
mod reach;
pub use reach::RowId;
mod scrollbar;
mod stalled;
mod tool_groups;
mod tool_row;
mod tools;
#[cfg(test)]
mod visibility_tests;
mod window;
#[cfg(test)]
pub use disclosure::Focus;

struct Cell {
    slice: SharedSlice,
    observed_at: std::time::Duration,
    expanded: bool,
    diff: Option<inline_diff::Diff>,
    shown: usize,
    cache: Option<CachedOutput>,
    height: Option<(u16, usize)>,
    committed: Vec<LineCell>,
    /// An unsealed partial line drawn once it had been hidden long enough;
    /// never a line boundary, so its line grows in place when the rest arrives.
    provisional: usize,
    /// When the open text's partial line was last seen first hidden.
    hidden_since: Option<std::time::Duration>,
}

/// A sealed assistant line. Appends never change an earlier line boundary.
struct LineCell {
    end: usize,
}

// Keep the rendered output and its
// width/theme key together, invalidating content changes at their owner.
struct CachedOutput {
    width: u16,
    theme: bool,
    rendered: Vec<Line<'static>>,
    row_epochs: Vec<u64>,
    source_end: usize,
    markdown: Option<markdown::Incremental>,
}

impl CachedOutput {
    fn rows(&self, kind: SliceKind) -> &[Line<'static>] {
        // Incremental Markdown retains its reserved heading, but prose never paints it.
        &self.rendered[usize::from(kind == SliceKind::Text)..]
    }
}

#[derive(PartialEq, Eq)]
struct ViewKey {
    revision: u64,
    width: u16,
    height: u16,
    scroll: usize,
    from_top: bool,
    light: bool,
}

#[derive(Clone, Copy)]
struct Window {
    index: usize,
    start: usize,
    end: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct PaintedRow {
    cell: usize,
    row: usize,
    epoch: u64,
}

pub struct Transcript {
    clock: std::time::Duration,
    live_compaction: Option<std::time::Duration>,
    /// Cached answer for [`Transcript::compacting`]'s cell scan, invalidated
    /// whenever the cells change. Interior mutability keeps `compacting` a
    /// read: the paint path and the deadline path both call it.
    compaction_cell: std::cell::Cell<Option<bool>>,
    /// Compaction ids that were already visible when the current turn became
    /// live. A durable `Running` phase in this set is history replayed from an
    /// interrupted turn, so the footer must not announce it as current. Identity
    /// is used rather than a clock reading or a cell index: replay and the turn
    /// start can share a clock tick, and a rebuilt page reuses no indices.
    turn_started: Option<BTreeSet<grapt_client::wire::MessageWireId>>,
    tool_groups: tool_groups::ToolGroups,
    cells: Vec<Cell>,
    window: Vec<Window>,
    painted: Vec<PaintedRow>,
    painted_area: Option<Rect>,
    tool_focus: Option<disclosure::Focus>,
    /// What a reply's chosen chip asks for, until the UI takes it.
    asked: Option<footer::Asked>,
    paint_epoch: u64,
    /// Counts the pages loaded, so a row named on one is never read on another.
    page: u64,
    raster: raster::Raster,
    pending: VecDeque<usize>,
    cached: VecDeque<usize>,
    renderer: Markdown,
    revision: u64,
    view: Option<ViewKey>,
    pub scroll: usize,
    pub from_top: bool,
    pub overflow: Option<(bool, usize)>,
    tail_anchor: Option<anchor::Tail>,
    seek: Option<window::Seek>,
    scrollbar_drag: Option<scrollbar::Drag>,
}

impl Default for Transcript {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for Transcript {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transcript").finish_non_exhaustive()
    }
}

impl Transcript {
    pub fn new() -> Self {
        Self {
            clock: std::time::Duration::ZERO,
            live_compaction: None,
            compaction_cell: std::cell::Cell::new(None),
            turn_started: None,
            tool_groups: tool_groups::ToolGroups::default(),
            cells: Vec::new(),
            window: Vec::new(),
            painted: Vec::new(),
            painted_area: None,
            tool_focus: None,
            asked: None,
            paint_epoch: 0,
            page: 0,
            raster: raster::Raster::default(),
            pending: VecDeque::new(),
            cached: VecDeque::new(),
            renderer: Markdown::new(),
            revision: 0,
            view: None,
            scroll: 0,
            from_top: false,
            overflow: None,
            tail_anchor: None,
            seek: None,
            scrollbar_drag: None,
        }
    }

    /// Recovery cannot skip an incomplete latest input and restore an older one.
    pub fn latest_prompt(&self) -> Option<(usize, &str)> {
        let cell = self.cells.iter().rev().find(|cell| {
            matches!(
                cell.slice.kind,
                SliceKind::User | SliceKind::Automated | SliceKind::SeatStartup
            )
        })?;
        (cell.slice.kind == SliceKind::User
            && cell.slice.closed
            && cell.slice.truncated_bytes == 0
            && crate::transcript::prompt::valid_prompt(&cell.slice.text))
        .then_some((cell.slice.ordinal, cell.slice.text.as_str()))
    }

    pub fn prompts(&self) -> impl Iterator<Item = &str> {
        self.cells
            .iter()
            .rev()
            .filter(|cell| {
                cell.slice.kind == SliceKind::User
                    && cell.slice.closed
                    && cell.slice.truncated_bytes == 0
            })
            .map(|cell| cell.slice.text.as_str())
    }

    /// Every loaded user prompt, newest first, as a rewind counts them: each
    /// one's text and whether that text is the whole prompt.
    pub fn checkpoint_prompts(&self) -> impl Iterator<Item = (&str, bool)> {
        self.cells
            .iter()
            .rev()
            .filter(|cell| cell.slice.kind == SliceKind::User && cell.slice.closed)
            .map(|cell| (cell.slice.text.as_str(), cell.slice.truncated_bytes == 0))
    }

    /// Every loaded reply's footer, oldest first, each marked when a finished
    /// compaction came between it and the reply before.
    pub fn replies(&self) -> Vec<(bool, &grapt_client::wire::AssistantFooter)> {
        let mut compacted = false;
        let mut replies = Vec::new();
        for cell in &self.cells {
            if cell
                .slice
                .compaction
                .as_ref()
                .is_some_and(|c| c.phase == grapt_client::wire::CompactionPhase::Completed)
            {
                compacted = true;
            }
            if let Some(footer) = cell.slice.footer.as_deref() {
                replies.push((std::mem::take(&mut compacted), footer));
            }
        }
        replies
    }

    pub fn set_wake(&self, wake: std::sync::mpsc::SyncSender<()>) {
        self.renderer.set_wake(wake);
    }

    pub fn refresh_highlights(&mut self) -> Result<bool, crate::transcript::HighlightError> {
        if !self.renderer.refresh()? {
            return Ok(false);
        }
        // Heights are unchanged: only the syntax colors arrived.
        for index in self.cached.drain(..) {
            self.cells[index].cache = None;
        }
        Ok(true)
    }

    pub fn update(&mut self, reset: bool, start: usize, rows: Vec<SharedSlice>) -> bool {
        let Some(rows) = self.defer_drag_update(reset, start, rows) else {
            return true;
        };
        self.pin_tail();
        if reset {
            self.page = self.page.saturating_add(1);
            self.seek = None;
            self.overflow = None;
            self.tool_groups.clear();
            self.tool_focus = None;
            self.cells.clear();
            // Paint state names cells by index: none of it may outlive them.
            self.window.clear();
            self.painted.clear();
            self.painted_area = None;
            self.compaction_cell.set(None);
            self.pending.clear();
            self.cached.clear();
            self.scroll = 0;
            self.from_top = false;
            self.tail_anchor = None;
        }
        let mut changed = reset;
        let mut tool_changes = Vec::new();
        for (offset, slice) in rows.into_iter().enumerate() {
            let index = start + offset;
            let affects_group = matches!(slice.kind, SliceKind::Tool | SliceKind::Reasoning)
                || self.cells.get(index).is_some_and(|cell| {
                    matches!(cell.slice.kind, SliceKind::Tool | SliceKind::Reasoning)
                });
            if let Some(old) = self.cells.get_mut(index) {
                if old.slice == slice {
                    continue;
                }
                // A compaction can start, finish or fail in place; the cached
                // scan is stale from here on.
                if old.slice.compaction != slice.compaction {
                    self.compaction_cell.set(None);
                }
                if old.slice.tool_id != slice.tool_id
                    || old.slice.compaction.as_ref().map(|c| &c.id)
                        != slice.compaction.as_ref().map(|c| &c.id)
                {
                    old.observed_at = self.clock;
                    if self.tool_focus.is_some_and(|focus| focus.cell() == index) {
                        self.tool_focus = None;
                    }
                    old.expanded = false;
                    old.diff = None;
                }
                // Reasoning is a lifecycle cell; running tools retain their
                // initial name/arguments until their terminal update.
                let tool_start = old.slice.tool_phase == Some(ToolPhase::Streaming)
                    && slice.tool_phase == Some(ToolPhase::Running);
                if (slice.kind == SliceKind::Reasoning
                    || (slice.kind == SliceKind::Tool && !tool_start))
                    && !slice.closed
                {
                    if tools::update_progress(old, &slice) {
                        changed = true;
                        tool_changes.push(index);
                    }
                    continue;
                }
                if slice.kind == SliceKind::Text {
                    changed |= update_text_cell(old, slice);
                    if ready_line(old) && !self.pending.contains(&index) {
                        self.pending.push_back(index);
                    }
                } else {
                    old.shown = if slice.kind == SliceKind::Reasoning {
                        0
                    } else {
                        slice.text.len()
                    };
                    old.diff = inline_diff::Diff::new(&slice, old.diff.as_ref());
                    old.slice = slice;
                    old.cache = None;
                    old.height = None;
                    changed = true;
                }
            } else if index == self.cells.len() {
                self.append_cell(slice);
                changed = true;
            }
            if affects_group {
                tool_changes.push(index);
            }
        }
        if changed {
            self.update_tool_groups(&tool_changes);
            self.revision = self.revision.saturating_add(1);
        }
        changed
    }

    pub fn recent_rows(&self, limit: usize) -> Vec<SharedSlice> {
        self.cells
            .iter()
            .skip(self.cells.len().saturating_sub(limit))
            .map(|cell| cell.slice.clone())
            .collect()
    }

    pub fn draining(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Drain oldest complete lines first, batching only
    /// under queue pressure. A partial line never schedules another paint.
    pub fn drain(&mut self) -> bool {
        self.pin_tail();
        let mut changed = false;
        let mut budget = 1;
        if self
            .pending
            .front()
            .and_then(|i| self.cells.get(*i))
            .is_some_and(|cell| {
                cell.slice.text[cell.shown..]
                    .bytes()
                    .filter(|b| *b == b'\n')
                    .take(5)
                    .count()
                    > 4
            })
        {
            budget = 8;
        }
        while budget > 0 {
            let Some(&index) = self.pending.front() else {
                break;
            };
            let Some(cell) = self.cells.get_mut(index) else {
                self.pending.pop_front();
                continue;
            };
            let remaining = &cell.slice.text[cell.shown..];
            let end = remaining
                .find('\n')
                .map(|i| cell.shown + i + 1)
                .or_else(|| {
                    (cell.slice.closed && !remaining.is_empty()).then_some(cell.slice.text.len())
                });
            if let Some(end) = end {
                cell.committed.push(LineCell { end });
                cell.shown = end;
                // The cached top-level prefix survives append-only source.
                cell.height = None;
                changed = true;
                budget -= 1;
            }
            if !ready_line(cell) {
                self.pending.pop_front();
            }
        }
        if changed {
            self.revision = self.revision.saturating_add(1);
        }
        changed
    }

    fn append_cell(&mut self, slice: SharedSlice) {
        let index = self.cells.len();
        let shown = match slice.kind {
            SliceKind::Reasoning => 0,
            SliceKind::Text if !slice.closed => 0,
            _ => slice.text.len(),
        };
        let committed = if slice.kind == SliceKind::Text {
            line_cells(&slice.text[..shown])
        } else {
            Vec::new()
        };
        let cell = Cell {
            observed_at: self.clock,
            diff: inline_diff::Diff::new(&slice, None),
            slice,
            expanded: false,
            shown,
            cache: None,
            height: None,
            committed,
            provisional: 0,
            hidden_since: None,
        };
        if ready_line(&cell) {
            self.pending.push_back(index);
        }
        self.cells.push(cell);
        // A new cell may carry a running compaction, or may be the
        // first cell of a turn that makes an existing one current.
        self.compaction_cell.set(None);
    }

    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    pub fn scrolled(&self) -> bool {
        self.scroll > 0 || self.from_top
    }

    #[cfg(test)]
    pub fn top(&mut self) {
        self.scroll = 0;
        self.from_top = true;
    }

    #[cfg(test)]
    pub fn painted_cells(&self) -> usize {
        self.cells
            .iter()
            .filter(|cell| cell.cache.is_some())
            .count()
    }
}

fn update_text_cell(old: &mut Cell, slice: SharedSlice) -> bool {
    let replacement = !slice.text.starts_with(&old.slice.text);
    let terminal = old.slice.closed != slice.closed;
    let unchanged_source =
        old.slice.text == slice.text && old.slice.truncated_bytes == slice.truncated_bytes;
    if replacement {
        old.shown = 0;
        old.provisional = 0;
        old.hidden_since = None;
        old.committed.clear();
        old.cache = None;
        old.height = None;
    }
    old.slice = slice;
    if terminal {
        // Closing the same source does not change its Markdown.
        // A pending final line changes source_end when drained;
        // highlight results invalidate through their own owner.
        if !unchanged_source {
            old.cache = None;
        }
        old.height = None;
    }
    replacement || terminal
}

fn ready_line(cell: &Cell) -> bool {
    cell.slice.kind == SliceKind::Text
        && cell.shown < cell.slice.text.len()
        && (cell.slice.closed || cell.slice.text[cell.shown..].contains('\n'))
}

fn line_cells(text: &str) -> Vec<LineCell> {
    let mut end = 0;
    text.split_inclusive('\n')
        .map(|line| {
            end += line.len();
            LineCell { end }
        })
        .collect()
}

#[cfg(test)]
mod tests;
