//! Cold grammar compilation never owns terminal input or frame rendering.
//! Source/theme keys follow the Markdown cache; only complete code fences
//! cross this bounded worker boundary, and plain text stays visible meanwhile.
use crate::transcript::palette::Palette;
use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};
use std::{
    collections::VecDeque,
    sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError},
    time::Duration,
};
use syntect::{easy::HighlightLines, highlighting::Theme, parsing::SyntaxSet};

const MAX_PENDING: usize = 3;
const MAX_CACHED: usize = 16;
/// How long the worker keeps its grammars once no fence arrives.
const IDLE: Duration = Duration::from_secs(30);

#[derive(Clone, PartialEq, Eq)]
struct Key {
    language: String,
    source: String,
    light: bool,
}

impl Key {
    fn names(&self, language: &str, source: &str, light: bool) -> bool {
        self.light == light && self.language == language && self.source == source
    }
}

/// What every fence is colored from. A syntax compiles its contexts on first
/// use, so keeping the set also keeps that work for the next fence.
struct Grammars {
    syntaxes: SyntaxSet,
    dark: Theme,
    light: Theme,
}

impl Grammars {
    fn new(syntaxes: SyntaxSet) -> Self {
        Self {
            syntaxes,
            dark: grapt_theme(Palette::new(false)),
            light: grapt_theme(Palette::new(true)),
        }
    }
}

struct Worker {
    requests: SyncSender<Key>,
    results: Receiver<(Key, Vec<Line<'static>>)>,
}

pub struct Highlighter {
    worker: Option<Worker>,
    wake: Option<SyncSender<()>>,
    pending: Vec<Key>,
    cached: VecDeque<(Key, Vec<Line<'static>>)>,
    failed: bool,
    error: Option<HighlightError>,
    remaining: usize,
}

impl std::fmt::Debug for Highlighter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Highlighter").finish_non_exhaustive()
    }
}

impl Default for Highlighter {
    fn default() -> Self {
        Self {
            worker: None,
            wake: None,
            pending: Vec::new(),
            cached: VecDeque::new(),
            failed: false,
            error: None,
            remaining: MAX_CACHED,
        }
    }
}

struct NotifyOnExit(Option<SyncSender<()>>);
impl Drop for NotifyOnExit {
    fn drop(&mut self) {
        if let Some(wake) = &self.0 {
            let _ = wake.try_send(());
        }
    }
}

/// Why syntax highlighting fell back to plain text.
#[derive(Debug, thiserror::Error)]
pub enum HighlightError {
    #[error("Syntax highlighting unavailable: {0}")]
    Unavailable(#[source] std::io::Error),
    #[error("Syntax highlighting worker stopped; showing plain text")]
    Stopped,
}

/// A bundled grammar dump that would not load.
type DumpError = Box<dyn std::error::Error>;

impl Highlighter {
    /// Completion paints cannot renew this budget, even when a source contains
    /// more distinct fences than the cache holds. Overflow stays plain until
    /// the source or viewport changes, rather than scheduling perpetual work.
    pub fn new_view(&mut self) {
        self.remaining = MAX_CACHED;
    }

    pub fn set_wake(&mut self, wake: SyncSender<()>) {
        self.wake = Some(wake);
    }

    fn start(&mut self) -> Result<(), std::io::Error> {
        let (requests, input) = mpsc::sync_channel::<Key>(MAX_PENDING);
        let (output, results) = mpsc::sync_channel(MAX_PENDING);
        let wake = self.wake.clone();
        let _worker = std::thread::Builder::new()
            .name("tui-r-highlight".into())
            .spawn(move || {
                let _exit = NotifyOnExit(wake.clone());
                // Drop the result sender BEFORE notifying on exit, including
                // unwinding, so an idle UI observes Disconnected at that wake.
                let output = output;
                serve(&input, IDLE, bundled, |key, rows| {
                    let delivered = output.send((key, rows)).is_ok();
                    if let Some(wake) = wake.as_ref().filter(|_| delivered) {
                        let _ = wake.try_send(());
                    }
                    delivered
                });
            })?;
        self.worker = Some(Worker { requests, results });
        Ok(())
    }

    pub fn rows(
        &mut self,
        language: &str,
        source: &str,
        palette: Palette,
    ) -> Option<Vec<Line<'static>>> {
        if self.failed || source.len() > 65_536 || language.len() > 128 {
            return None;
        }
        let named = |key: &Key| key.names(language, source, palette.light);
        if let Some((_, rows)) = self.cached.iter().find(|(old, _)| named(old)) {
            return Some(rows.clone());
        }
        if self.pending.len() >= MAX_PENDING
            || self.remaining == 0
            || self.pending.iter().any(named)
        {
            return None;
        }
        let key = Key {
            language: language.into(),
            source: source.into(),
            light: palette.light,
        };
        if self.worker.is_none() {
            if let Err(error) = self.start() {
                self.failed = true;
                self.error = Some(HighlightError::Unavailable(error));
                return None;
            }
        }
        if let Some(worker) = &self.worker {
            match worker.requests.try_send(key.clone()) {
                Ok(()) => {
                    self.remaining -= 1;
                    self.pending.push(key);
                }
                Err(mpsc::TrySendError::Full(_)) => {}
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    self.failed = true;
                    self.error = Some(HighlightError::Stopped);
                }
            }
        }
        None
    }

    pub fn refresh(&mut self) -> Result<bool, HighlightError> {
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        if self.failed {
            return Ok(false);
        }
        let mut changed = false;
        if let Some(worker) = &self.worker {
            for _ in 0..MAX_PENDING {
                match worker.results.try_recv() {
                    Ok((key, rows)) => {
                        self.pending.retain(|old| old != &key);
                        self.cached.push_back((key, rows));
                        while self.cached.len() > MAX_CACHED {
                            self.cached.pop_front();
                        }
                        changed = true;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        self.failed = true;
                        return Err(HighlightError::Stopped);
                    }
                }
            }
        }
        Ok(changed)
    }
}

pub fn plain(source: &str, palette: Palette) -> Vec<Line<'static>> {
    source
        .split_inclusive('\n')
        .map(|line| {
            Line::styled(
                line.trim_end_matches('\n').to_owned(),
                palette.normal().bg(palette.panel),
            )
        })
        .collect()
}

/// Color each fence that arrives until the requests end, the grammars will not
/// load, or `deliver` refuses a result. The grammars load with the first fence
/// and are dropped after `idle` without one; the wait after that has no
/// timeout, so an idle terminal is neither holding them nor waking for them.
fn serve(
    input: &Receiver<Key>,
    idle: Duration,
    load: impl Fn() -> Result<Grammars, DumpError>,
    mut deliver: impl FnMut(Key, Vec<Line<'static>>) -> bool,
) {
    while let Ok(first) = input.recv() {
        let Ok(grammars) = load() else {
            return;
        };
        let mut next = Ok(first);
        while let Ok(key) = next {
            let rows = render(&key, &grammars);
            if !deliver(key, rows) {
                return;
            }
            next = input.recv_timeout(idle);
        }
        if next == Err(RecvTimeoutError::Disconnected) {
            return;
        }
    }
}

/// Every bundled grammar as one set. Each grammar's contexts stay compressed
/// until a fence in that language is highlighted.
fn bundled() -> Result<Grammars, DumpError> {
    syntect::dumps::from_uncompressed_data(include_bytes!(concat!(
        env!("OUT_DIR"),
        "/grammars.bin"
    )))
    .map(Grammars::new)
    .map_err(DumpError::from)
}

fn to_syntect(color: Color) -> syntect::highlighting::Color {
    match color {
        Color::Rgb(r, g, b) => syntect::highlighting::Color { r, g, b, a: 0xFF },
        _ => syntect::highlighting::Color {
            r: 0xE8,
            g: 0xE3,
            b: 0xEA,
            a: 0xFF,
        },
    }
}

fn scope_item(
    selectors: &str,
    fg: Color,
    italic: bool,
) -> Option<syntect::highlighting::ThemeItem> {
    let scope = selectors
        .parse::<syntect::highlighting::ScopeSelectors>()
        .ok()?;
    Some(syntect::highlighting::ThemeItem {
        scope,
        style: syntect::highlighting::StyleModifier {
            foreground: Some(to_syntect(fg)),
            background: None,
            font_style: if italic {
                Some(syntect::highlighting::FontStyle::ITALIC)
            } else {
                None
            },
        },
    })
}

fn grapt_theme(palette: Palette) -> Theme {
    let mut theme = Theme::default();
    theme.settings.foreground = Some(to_syntect(palette.text));
    theme.settings.background = Some(to_syntect(palette.panel));
    let rules = [
        (
            "comment, punctuation.definition.comment",
            palette.code_comment(),
            true,
        ),
        (
            "string, punctuation.definition.string, markup.inserted",
            palette.code_string(),
            false,
        ),
        (
            "constant.numeric, constant.language, constant.character, constant.other",
            palette.code_number(),
            false,
        ),
        (
            "keyword, storage, storage.type, storage.modifier, support.type, entity.name.tag",
            palette.code_keyword(),
            false,
        ),
    ];
    theme.scopes = rules
        .into_iter()
        .filter_map(|(sel, fg, italic)| scope_item(sel, fg, italic))
        .collect();
    theme
}

fn render(key: &Key, grammars: &Grammars) -> Vec<Line<'static>> {
    let palette = Palette::new(key.light);
    let syntaxes = &grammars.syntaxes;
    let syntax = syntaxes
        .find_syntax_by_token(&key.language)
        .unwrap_or_else(|| syntaxes.find_syntax_plain_text());
    let theme = if key.light {
        &grammars.light
    } else {
        &grammars.dark
    };
    let mut highlight = HighlightLines::new(syntax, theme);
    key.source
        .split_inclusive('\n')
        .map(|line| {
            let spans = match highlight.highlight_line(line, syntaxes) {
                Ok(parts) => parts
                    .into_iter()
                    .map(|(style, text)| {
                        let mut ratatui_style = Style::default()
                            .fg(Color::Rgb(
                                style.foreground.r,
                                style.foreground.g,
                                style.foreground.b,
                            ))
                            .bg(palette.panel);
                        if style
                            .font_style
                            .contains(syntect::highlighting::FontStyle::ITALIC)
                        {
                            ratatui_style =
                                ratatui_style.add_modifier(ratatui::style::Modifier::ITALIC);
                        }
                        Span::styled(text.trim_end_matches('\n').to_owned(), ratatui_style)
                    })
                    .collect(),
                Err(_) => vec![Span::styled(
                    line.trim_end_matches('\n').to_owned(),
                    palette.normal().bg(palette.panel),
                )],
            };
            Line::from(spans)
        })
        .collect()
}

#[cfg(test)]
mod tests;
