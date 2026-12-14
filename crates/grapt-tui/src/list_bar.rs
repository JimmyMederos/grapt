//! A picker list's vertical scrollbar. Painting and pointer hit tests build
//! the same widget, so a press lands on exactly the thumb the user sees. The
//! bar shows the selected row's place in the list, so moving it moves the
//! selection, and the list follows the selection into view.
use crate::transcript::palette::Palette;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState, StatefulWidget},
    Frame,
};

const THUMB: &str = "█";

/// The bar a picker last painted, and a thumb drag in progress.
#[derive(Default)]
pub struct ListBar {
    /// Empty while the list fits and no bar is painted.
    area: Rect,
    total: usize,
    viewport: usize,
    /// Rows between the thumb's top and the pointer holding it.
    grab: Option<u16>,
}

impl ListBar {
    /// Forget the painted bar; a frame that paints none takes no presses.
    pub fn hide(&mut self) {
        self.area = Rect::default();
    }

    /// Paint the bar down the right edge of `list` for row `position` of
    /// `total`, `viewport` rows of which are shown at once.
    pub fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        list: Rect,
        (total, viewport, position): (usize, usize, usize),
        palette: Palette,
    ) {
        let area = Rect {
            x: list.right().saturating_sub(1),
            width: list.width.min(1),
            ..list
        };
        *self = Self {
            area,
            total,
            viewport,
            grab: self.grab,
        };
        frame.render_stateful_widget(
            widget()
                .track_style(palette.normal().bg(palette.panel).fg(palette.rule()))
                .thumb_style(palette.normal().bg(palette.panel).fg(palette.muted)),
            area,
            &mut self.state(position),
        );
    }

    /// The row a pointer event moves the list to from `position`: the wheel
    /// steps `wheel` rows, a press on the track pages toward the pointer and
    /// a held thumb follows it. `None` when the event is not the bar's.
    pub fn pointer(&mut self, event: MouseEvent, position: usize, wheel: usize) -> Option<usize> {
        let last = self.total.saturating_sub(1);
        let page = self.viewport.max(1);
        match event.kind {
            MouseEventKind::ScrollUp => Some(position.saturating_sub(wheel)),
            MouseEventKind::ScrollDown => Some(position.saturating_add(wheel).min(last)),
            MouseEventKind::Up(MouseButton::Left) => self.grab.take().map(|_| position),
            MouseEventKind::Drag(MouseButton::Left) => {
                let offset = self.grab?;
                Some(self.follow(event.row.saturating_sub(offset), position))
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.grab = None;
                if !self.area.contains(Position::new(event.column, event.row)) {
                    return None;
                }
                let thumb = self.thumb(position)?;
                Some(if event.row < thumb.y {
                    position.saturating_sub(page)
                } else if event.row >= thumb.bottom() {
                    position.saturating_add(page).min(last)
                } else {
                    self.grab = Some(event.row - thumb.y);
                    position
                })
            }
            _ => None,
        }
    }

    fn state(&self, position: usize) -> ScrollbarState {
        ScrollbarState::new(self.total)
            .viewport_content_length(self.viewport)
            .position(position)
    }

    /// The thumb as painted for `position`.
    fn thumb(&self, position: usize) -> Option<Rect> {
        if self.area.is_empty() {
            return None;
        }
        let mut buffer = Buffer::empty(self.area);
        widget().render(self.area, &mut buffer, &mut self.state(position));
        let x = self.area.x;
        let first =
            (self.area.y..self.area.bottom()).find(|y| buffer[(x, *y)].symbol() == THUMB)?;
        let height = (first..self.area.bottom())
            .take_while(|y| buffer[(x, *y)].symbol() == THUMB)
            .count();
        Some(Rect::new(x, first, 1, u16::try_from(height).ok()?))
    }

    /// The row whose thumb would begin at screen row `top`.
    fn follow(&self, top: u16, position: usize) -> usize {
        let Some(thumb) = self.thumb(position) else {
            return position;
        };
        let travel = self.area.height.saturating_sub(thumb.height);
        if travel == 0 {
            return position;
        }
        let moved = usize::from(top.clamp(self.area.y, self.area.y + travel) - self.area.y);
        let span = self.total.saturating_sub(1);
        (moved * span + usize::from(travel) / 2) / usize::from(travel)
    }
}

fn widget() -> Scrollbar<'static> {
    Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(None)
        .end_symbol(None)
        .thumb_symbol(THUMB)
}
