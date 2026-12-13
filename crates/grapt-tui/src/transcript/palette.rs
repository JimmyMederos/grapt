use ratatui::{
    buffer::Buffer,
    style::{Color, Style},
};

/// Grapt brand palette: dark keeps the terminal's own canvas, light paints
/// its own so it reads on any terminal. Pink is reserved for user input,
/// active work, and focus; amber for self-healing notices / high context;
/// red for failures and bypass mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub light: bool,
    pub background: Color,
    pub panel: Color,
    pub text: Color,
    /// Readable secondary text: controls, placeholders, hints, line numbers
    /// and reply footers.
    pub muted: Color,
    pub accent: Color,
    pub good: Color,
    pub bad: Color,
}

impl Palette {
    pub fn new(light: bool) -> Self {
        if light {
            Self {
                light,
                // A light theme brings its own canvas: on a dark terminal
                // the terminal's default would put dark ink on black.
                background: Color::Rgb(0xFA, 0xF8, 0xFB),
                panel: Color::Rgb(0xEF, 0xEB, 0xF1),
                text: Color::Rgb(0x22, 0x1C, 0x25),
                muted: Color::Rgb(0x62, 0x59, 0x68),
                accent: Color::Rgb(0xB8, 0x0F, 0x66),
                good: Color::Rgb(0x1A, 0x66, 0x34),
                bad: Color::Rgb(0xA1, 0x26, 0x26),
            }
        } else {
            Self {
                light,
                background: Color::Reset,
                panel: Color::Rgb(0x14, 0x11, 0x16),
                text: Color::Rgb(0xE8, 0xE3, 0xEA),
                muted: Color::Rgb(0xA3, 0x98, 0xA8),
                accent: Color::Rgb(0xFF, 0x49, 0xAE),
                good: Color::Rgb(0x7F, 0xD4, 0x9A),
                bad: Color::Rgb(0xF0, 0x8A, 0x8A),
            }
        }
    }

    /// Give every cell a widget left at the terminal's default the light
    /// canvas and ink, so no corner of a light frame shows the terminal's
    /// own colours through it. Dark frames stay terminal-native.
    pub fn ground(self, buffer: &mut Buffer) {
        if !self.light {
            return;
        }
        for cell in &mut buffer.content {
            if cell.bg == Color::Reset {
                cell.bg = self.background;
            }
            if cell.fg == Color::Reset {
                cell.fg = self.text;
            }
        }
    }

    pub fn normal(self) -> Style {
        Style::default().fg(self.text).bg(self.background)
    }

    /// Faint colour for separators and decoration only: rules, borders,
    /// rails, `·` separators and status dots. Text a user reads is `muted`.
    pub fn faint(self) -> Color {
        if self.light {
            Color::Rgb(0xB9, 0xB0, 0xBD)
        } else {
            Color::Rgb(0x4B, 0x44, 0x50)
        }
    }

    /// Subtle hairline rule colour for composer dividers and modal borders.
    pub fn rule(self) -> Color {
        self.faint()
    }

    /// Light pink for the mode chip and the second working chevron.
    pub fn accent_light(self) -> Color {
        if self.light {
            Color::Rgb(0xA8, 0x0F, 0x5E)
        } else {
            Color::Rgb(0xFF, 0x8A, 0xCB)
        }
    }

    /// Lilac for names and things the user is adding: project and lead names,
    /// helper names, `@mentions`, prompt chips, and minor headings. It stands
    /// apart from muted secondary text without competing with pink, which
    /// stays reserved for what waits on the user.
    pub fn slate(self) -> Color {
        if self.light {
            Color::Rgb(0x62, 0x44, 0x73)
        } else {
            Color::Rgb(0xB9, 0xA1, 0xCF)
        }
    }

    /// Amber for self-healing notices and context above 85%.
    pub fn amber(self) -> Color {
        if self.light {
            Color::Rgb(0x7A, 0x53, 0x00)
        } else {
            Color::Rgb(0xE8, 0xBF, 0x6A)
        }
    }

    /// Full-width background tint for the selected row in any list.
    pub fn selection(self) -> Color {
        if self.light {
            Color::Rgb(0xE4, 0xDC, 0xE8)
        } else {
            Color::Rgb(0x2A, 0x22, 0x30)
        }
    }

    /// Diff `+` added-line background tint.
    pub fn diff_add_bg(self) -> Color {
        if self.light {
            Color::Rgb(0xDF, 0xF3, 0xE5)
        } else {
            Color::Rgb(0x15, 0x26, 0x1B)
        }
    }

    /// Diff `-` removed-line background tint.
    pub fn diff_del_bg(self) -> Color {
        if self.light {
            Color::Rgb(0xFB, 0xE3, 0xE3)
        } else {
            Color::Rgb(0x2A, 0x15, 0x17)
        }
    }

    /// Background behind inline code (text stays normal text colour).
    pub fn code_tint(self) -> Color {
        if self.light {
            Color::Rgb(0xE6, 0xDF, 0xE9)
        } else {
            Color::Rgb(0x23, 0x1D, 0x27)
        }
    }

    /// Syntax colour for keywords and storage modifiers (never pink).
    pub fn code_keyword(self) -> Color {
        if self.light {
            Color::Rgb(0x5D, 0x43, 0x9A)
        } else {
            Color::Rgb(0xB9, 0xA3, 0xE3)
        }
    }

    /// Syntax colour for string literals.
    pub fn code_string(self) -> Color {
        if self.light {
            Color::Rgb(0x27, 0x68, 0x38)
        } else {
            Color::Rgb(0x9F, 0xD4, 0xA8)
        }
    }

    /// Syntax colour for numbers and constants.
    pub fn code_number(self) -> Color {
        if self.light {
            Color::Rgb(0x7A, 0x53, 0x00)
        } else {
            Color::Rgb(0xE8, 0xBF, 0x6A)
        }
    }

    /// Syntax colour for comments (paired with ITALIC).
    pub fn code_comment(self) -> Color {
        if self.light {
            Color::Rgb(0x8E, 0x85, 0x92)
        } else {
            Color::Rgb(0x6A, 0x62, 0x70)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Palette;
    use ratatui::style::Color;

    /// WCAG 2 relative luminance; a colour that is not RGB has none.
    fn luminance(color: Color) -> f64 {
        let Color::Rgb(r, g, b) = color else {
            return f64::NAN;
        };
        let channel = |c: u8| {
            let c = f64::from(c) / 255.0;
            if c <= 0.039_28 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
    }

    #[test]
    fn light_ink_reads_at_wcag_aa_on_every_light_surface() {
        let p = Palette::new(true);
        let inks = [
            ("text", p.text),
            ("muted", p.muted),
            ("slate", p.slate()),
            ("accent", p.accent),
            ("chip", p.accent_light()),
            ("amber", p.amber()),
            ("good", p.good),
            ("bad", p.bad),
        ];
        for (surface, ground) in [
            ("canvas", p.background),
            ("panel", p.panel),
            ("selected row", p.selection()),
        ] {
            for (name, ink) in inks {
                let (a, b) = (luminance(ink), luminance(ground));
                let ratio = (a.max(b) + 0.05) / (a.min(b) + 0.05);
                assert!(ratio >= 4.5, "{name} on {surface} is {ratio:.2}:1");
            }
        }
    }
}
