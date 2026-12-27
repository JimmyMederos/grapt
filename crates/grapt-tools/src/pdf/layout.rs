//! Position text runs without sorting them out of content stream order.
use super::font::Encoding;
use super::widths::Advance;
use std::rc::Rc;

#[derive(Clone)]
pub(super) struct Style {
    pub encoding: Option<Rc<Encoding>>,
    pub size: f64,
    pub scale: f64,
    pub character: f64,
    pub word: f64,
    pub leading: f64,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            encoding: None,
            size: 1.0,
            scale: 1.0,
            character: 0.0,
            word: 0.0,
            leading: 0.0,
        }
    }
}

// Td is relative to the line matrix, not the position after the last glyph.
// Showing text and TJ adjustments advance only the text matrix.
pub(super) struct Cursor {
    line: [f64; 6],
    distance: f64,
    last_end: Option<(f64, f64)>,
    repositioned: bool,
    estimated: bool,
}

impl Default for Cursor {
    fn default() -> Self {
        Self {
            line: [1., 0., 0., 1., 0., 0.],
            distance: 0.,
            last_end: None,
            repositioned: false,
            estimated: false,
        }
    }
}

impl Cursor {
    pub fn place(&mut self, matrix: [f64; 6]) {
        self.line = matrix;
        self.distance = 0.;
        self.repositioned = true;
    }

    pub fn translate(&mut self, x: f64, y: f64) {
        let [a, b, c, d, e, f] = self.line;
        self.place([a, b, c, d, e + a * x + c * y, f + b * x + d * y]);
    }

    fn position(&self) -> (f64, f64) {
        let [a, b, _, _, x, y] = self.line;
        (x + a * self.distance, y + b * self.distance)
    }

    pub fn adjust(&mut self, shift: f64, style: &Style) {
        self.distance -= shift * style.size * style.scale / 1000.;
    }

    pub fn advance(&mut self, run: Advance, style: &Style) {
        self.distance += style.scale
            * (run.units * style.size / 1000.
                + run.glyphs as f64 * style.character
                + run.spaces as f64 * style.word);
        self.estimated = run.missing || (!self.repositioned && self.estimated);
        self.repositioned = false;
        self.last_end = Some(self.position());
    }

    pub fn separator(&self, style: &Style, space: Option<f64>) -> Option<char> {
        let (last_x, last_y) = self.last_end?;
        let (x, y) = self.position();
        let [a, b, ..] = self.line;
        let (dx, dy) = (x - last_x, y - last_y);
        let norm = a.hypot(b);
        let em = style.size * style.scale * norm;
        if !em.is_finite() || em.abs() < 1e-8 {
            return self.repositioned.then_some(' ');
        }
        // Project onto the current baseline, including rotated or scaled Tm.
        if (a * dy - b * dx).abs() / norm > 0.01 {
            return Some('\n');
        }
        let gap = (a * dx + b * dy) / norm / em;
        let word = space.map_or(0.18, |w| (0.4 * w).clamp(0.08, 0.18));
        let column = space.map_or(0.8, |w| (1.5 * w).clamp(0.4, 0.8));
        if gap >= column {
            Some('\t')
        } else if gap >= word || (self.repositioned && (self.estimated || gap < -0.1)) {
            Some(' ')
        } else {
            None
        }
    }
}
