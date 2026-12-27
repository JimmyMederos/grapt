//! Position text runs without sorting them out of content stream order.
use super::font::Encoding;
use super::widths::Advance;
use super::PdfError;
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
    last_start: (f64, f64),
}

impl Default for Cursor {
    fn default() -> Self {
        Self {
            line: [1., 0., 0., 1., 0., 0.],
            distance: 0.,
            last_end: None,
            repositioned: false,
            estimated: false,
            last_start: (0., 0.),
        }
    }
}

impl Cursor {
    pub fn place(&mut self, matrix: [f64; 6]) {
        self.line = matrix;
        self.distance = 0.;
        self.repositioned = true;
    }

    pub fn translate(&mut self, x: f64, y: f64) -> Result<(), PdfError> {
        let [a, b, c, d, e, f] = self.line;
        self.place([
            a,
            b,
            c,
            d,
            finite(e + a * x + c * y)?,
            finite(f + b * x + d * y)?,
        ]);
        Ok(())
    }

    fn position(&self) -> Result<(f64, f64), PdfError> {
        let [a, b, _, _, x, y] = self.line;
        Ok((
            finite(x + a * self.distance)?,
            finite(y + b * self.distance)?,
        ))
    }

    pub fn adjust(&mut self, shift: f64, style: &Style) -> Result<(), PdfError> {
        self.distance = finite(self.distance - shift * style.size * style.scale / 1000.)?;
        Ok(())
    }

    pub fn advance(&mut self, run: Advance, style: &Style) -> Result<(), PdfError> {
        self.last_start = self.position()?;
        let advance = style.scale
            * (run.ems * style.size
                + run.glyphs as f64 * style.character
                + run.spaces as f64 * style.word);
        self.distance = finite(self.distance + advance)?;
        self.estimated = run.missing || (!self.repositioned && self.estimated);
        self.repositioned = false;
        self.last_end = Some(self.position()?);
        Ok(())
    }

    pub fn separator(&self, style: &Style, space: Option<f64>) -> Result<Option<char>, PdfError> {
        let Some((last_x, last_y)) = self.last_end else {
            return Ok(None);
        };
        let (x, y) = self.position()?;
        let [a, b, ..] = self.line;
        let (dx, dy) = (finite(x - last_x)?, finite(y - last_y)?);
        let norm = finite(a.hypot(b))?;
        let em = finite(style.size * style.scale * norm)?;
        if em.abs() < 1e-8 {
            return Ok(self.repositioned.then_some(' '));
        }
        // Project onto the current baseline, including rotated or scaled Tm.
        if finite((a * dy - b * dx) / norm)?.abs() > 0.01 {
            return Ok(Some('\n'));
        }
        let gap = finite((a * dx + b * dy) / norm / em)?;
        // Explicit positions are stronger evidence of a break than kerning
        // inside TJ. Keep the latter tolerant of small spacing adjustments.
        let word = if self.repositioned { 0.10 } else { 0.18 };
        let column = space.map_or(0.9, |w| (1.8 * w).clamp(0.45, 0.9));
        if gap >= column {
            return Ok(Some('\t'));
        }
        if self.estimated && self.repositioned {
            // An estimated half-em advance can overshoot narrow glyphs.
            // Distinguish short forward steps from actual backward jumps.
            let (sx, sy) = self.last_start;
            let step = finite((a * (x - sx) + b * (y - sy)) / norm / em)?;
            if step > 0. && step <= 0.65 {
                return Ok(None);
            }
            return Ok(Some(' '));
        }
        Ok((gap >= word || (self.repositioned && gap < -0.1)).then_some(' '))
    }
}

fn finite(number: f64) -> Result<f64, PdfError> {
    if number.is_finite() {
        Ok(number)
    } else {
        Err(PdfError::Malformed("non-finite text position"))
    }
}
