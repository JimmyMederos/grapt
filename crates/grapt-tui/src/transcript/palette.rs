use ratatui::style::{Color, Style};

/// Grapt brand palette: terminal-native background with hot-pink reserved for
/// user input, active work, and focus. Everything else stays crisp white/grey.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub light: bool,
    pub background: Color,
    pub panel: Color,
    pub text: Color,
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
                background: Color::Reset,
                panel: Color::Rgb(236, 237, 242),
                text: Color::Rgb(24, 24, 28),
                muted: Color::Rgb(104, 108, 120),
                accent: Color::Rgb(219, 24, 122),
                good: Color::Rgb(21, 128, 61),
                bad: Color::Rgb(185, 28, 28),
            }
        } else {
            Self {
                light,
                background: Color::Reset,
                panel: Color::Rgb(24, 24, 30),
                text: Color::Rgb(236, 236, 240),
                muted: Color::Rgb(126, 128, 138),
                accent: Color::Rgb(255, 42, 148),
                good: Color::Rgb(110, 231, 152),
                bad: Color::Rgb(248, 113, 113),
            }
        }
    }

    pub fn normal(self) -> Style {
        Style::default().fg(self.text).bg(self.background)
    }

    /// Subtle hairline rule colour for composer dividers and modal borders.
    pub fn rule(self) -> Color {
        if self.light {
            Color::Rgb(198, 200, 210)
        } else {
            Color::Rgb(54, 56, 66)
        }
    }

    /// Light pink highlight for the logo fold and animated `››` spinner.
    pub fn accent_light(self) -> Color {
        if self.light {
            Color::Rgb(240, 72, 158)
        } else {
            Color::Rgb(255, 137, 202)
        }
    }

    /// Deep magenta shadow for the logo fold and animated `››` spinner.
    pub fn accent_deep(self) -> Color {
        if self.light {
            Color::Rgb(176, 18, 98)
        } else {
            Color::Rgb(196, 23, 134)
        }
    }
}
