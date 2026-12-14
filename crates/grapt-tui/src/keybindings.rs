// Copyright 2025 OpenAI. Licensed under Apache-2.0.
// Modified to use existing native
// action owners, modal precedence and caller-supplied elapsed time.
mod config;
mod stroke;
use crate::action_spec::Action;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::{path::Path, time::Duration};
use stroke::Stroke;

/// Why a binding override in the native TUI settings was refused.
#[derive(Debug, thiserror::Error)]
pub enum BindingError {
    #[error("Use a key such as ctrl-p, shift-enter or f3")]
    KeyShape,
    #[error("Repeated modifier in {0}")]
    RepeatedModifier(String),
    #[error("Missing key")]
    MissingKey,
    #[error("Invalid key {0}")]
    InvalidKey(String),
    #[error("Unknown key {0}")]
    UnknownKey(String),
    #[error("Use a named Backspace, Tab, Enter or Esc in a chord; terminal control aliases are ambiguous")]
    AmbiguousControl,
    #[error("Use false to disable an action")]
    DisableWithFalse,
    #[error("At most eight alternative bindings are allowed per action")]
    TooManyAlternatives,
    #[error("{0}")]
    Syntax(#[from] serde_json::Error),
    #[error("Too many action overrides")]
    TooManyOverrides,
    #[error("Leader must use Ctrl, Alt or a function key; Ctrl+A and Ctrl+C are reserved")]
    LeaderKey,
    #[error("Chord timeout_ms must be between 100 and 10000")]
    Timeout,
    #[error("Conflicting bindings for {first} and {second}: {label}")]
    Conflict {
        first: &'static str,
        second: &'static str,
        label: String,
    },
    #[error("Unknown native action {0}")]
    UnknownAction(String),
    #[error("Ctrl+A is fixed as Connect; remove the connect override")]
    FixedConnect,
    #[error("A binding may contain at most 128 bytes")]
    TooLong,
    #[error("A leader binding requires an enabled leader")]
    LeaderDisabled,
    #[error("Use one key or a two-key chord, such as ctrl-x p or leader p")]
    ChordShape,
    #[error(
        "Action shortcuts start with Ctrl, Alt or a function key; Ctrl+A and Ctrl+C are reserved"
    )]
    ReservedStart,
    #[error("Esc cancels a chord; choose another completion key")]
    EscCompletion,
}

/// Why the native TUI settings file could not be used.
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("Cannot read native TUI settings {}: {source}", path.display())]
    Open {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("Cannot read native TUI settings: {0}")]
    Read(#[source] std::io::Error),
    #[error("Native TUI settings exceed 64 KiB")]
    TooLarge,
    #[error("Invalid native TUI settings {}: {source}", path.display())]
    Invalid {
        path: std::path::PathBuf,
        #[source]
        source: BindingError,
    },
}

/// A startup read of the settings, shown with any control text made literal.
#[derive(Debug, thiserror::Error)]
#[error("{}", crate::transcript::markdown::literal(&.0.to_string()))]
pub struct BindingsLoadError(#[source] SettingsError);

#[derive(Clone)]
struct Binding {
    action: Action,
    first: Stroke,
    then: Option<Stroke>,
}
impl Binding {
    fn conflicts(&self, other: &Self) -> bool {
        self.first == other.first
            && (self.then.is_none() || other.then.is_none() || self.then == other.then)
    }
    fn label(&self) -> String {
        self.then.map_or_else(
            || self.first.label(),
            |then| format!("{} {}", self.first.label(), then.label()),
        )
    }
}
pub struct Bindings {
    rows: Vec<Binding>,
    timeout: Duration,
}
impl Default for Bindings {
    fn default() -> Self {
        let mut rows: Vec<_> = crate::action_spec::SPECS
            .iter()
            .filter_map(|spec| {
                Some(Binding {
                    action: spec.action,
                    first: Stroke {
                        code: spec.key?,
                        modifiers: spec.modifiers,
                    },
                    then: None,
                })
            })
            .collect();
        rows.push(Binding {
            action: Action::Sessions,
            first: Stroke {
                code: KeyCode::Char('x'),
                modifiers: KeyModifiers::CONTROL,
            },
            then: Some(Stroke {
                code: KeyCode::Char('l'),
                modifiers: KeyModifiers::NONE,
            }),
        });
        for slot in 1..=9 {
            rows.push(Binding {
                action: Action::SessionSlot(slot),
                first: Stroke {
                    code: KeyCode::Char('x'),
                    modifiers: KeyModifiers::CONTROL,
                },
                then: Some(Stroke {
                    code: KeyCode::Char(char::from(b'0' + slot)),
                    modifiers: KeyModifiers::NONE,
                }),
            });
        }
        Self {
            rows,
            timeout: Duration::from_secs(1),
        }
    }
}
impl Bindings {
    pub fn load(root: &Path) -> Result<Self, BindingsLoadError> {
        config::load(root).map_err(BindingsLoadError)
    }
    pub fn label(&self, action: Action) -> String {
        self.shortcut(action).unwrap_or_else(|| "Unbound".into())
    }
    pub fn shortcut(&self, action: Action) -> Option<String> {
        let labels: Vec<_> = self
            .rows
            .iter()
            .filter(|r| r.action == action)
            .map(Binding::label)
            .collect();
        if labels.is_empty() {
            None
        } else {
            Some(labels.join(" / "))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Context {
    Main,
    Overlay,
    Models,
    Sessions,
    Recall,
    Grants,
    Palette,
    Questions,
    Exclusive,
}
impl Context {
    fn allows(self, action: Action) -> bool {
        match self {
            Self::Main => true,
            Self::Overlay | Self::Models | Self::Recall | Self::Grants | Self::Palette => {
                matches!(action, Action::Palette | Action::Help)
            }
            Self::Sessions => matches!(
                action,
                Action::Palette | Action::Help | Action::SessionSlot(_)
            ),
            Self::Questions => action == Action::Questions,
            Self::Exclusive => false,
        }
    }
    fn owns(self, key: Stroke) -> bool {
        match self {
            Self::Models => {
                key.code == KeyCode::Char('u') && key.modifiers == KeyModifiers::CONTROL
            }
            Self::Sessions => {
                key.modifiers == KeyModifiers::CONTROL
                    && matches!(key.code, KeyCode::Char('b' | 'd' | 'g' | 'r' | 'u'))
            }
            Self::Recall => {
                key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('r' | 's' | 'c'))
            }
            Self::Grants => {
                key.modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && matches!(key.code, KeyCode::Char(_))
                    && !(key.code == KeyCode::Char('p') && key.modifiers == KeyModifiers::CONTROL)
            }
            _ => false,
        }
    }
}
#[derive(Default)]
pub struct Matcher {
    pending: Option<(Stroke, Context, Duration)>,
    hint: Option<String>,
}
pub enum Match {
    Pass,
    Consumed,
    Action(Action),
}
impl Matcher {
    pub fn hint(&self) -> Option<&str> {
        self.hint.as_deref()
    }
    pub fn cancel(&mut self) -> bool {
        let changed = self.pending.take().is_some();
        self.hint = None;
        changed
    }
    /// How long until a pending chord expires; an idle loop wakes for it.
    pub fn wait(&self, now: Duration, bindings: &Bindings) -> Option<Duration> {
        self.pending
            .map(|(_, _, at)| bindings.timeout.saturating_sub(now.saturating_sub(at)))
    }
    pub fn expire(&mut self, context: Context, now: Duration, bindings: &Bindings) -> bool {
        if self.pending.is_some_and(|(_, old, at)| {
            old != context || now.saturating_sub(at) >= bindings.timeout
        }) {
            return self.cancel();
        }
        false
    }
    pub fn advance(
        &mut self,
        event: KeyEvent,
        bindings: &Bindings,
        context: Context,
        now: Duration,
    ) -> Match {
        self.expire(context, now, bindings);
        let stroke = Stroke::event(event);
        if context.owns(stroke) {
            self.cancel();
            return Match::Pass;
        }
        // Form fields retain their editing, answer and decline controls. Only
        // a function key can start a configurable shortcut inside the board.
        if context == Context::Questions
            && ((self.pending.is_none() && !matches!(stroke.code, KeyCode::F(_)))
                || (stroke.modifiers == KeyModifiers::CONTROL
                    && matches!(stroke.code, KeyCode::Char('s' | 'r' | 'e' | 'o'))))
        {
            self.cancel();
            return Match::Pass;
        }
        if event.kind != KeyEventKind::Press {
            return if self.pending.is_some()
                || bindings
                    .rows
                    .iter()
                    .any(|row| context.allows(row.action) && row.first == stroke)
            {
                Match::Consumed
            } else {
                Match::Pass
            };
        }
        if self.pending.is_some() && stroke.cancels_chord() {
            self.cancel();
            return Match::Consumed;
        }
        if let Some((prefix, _, _)) = self.pending.take() {
            self.hint = None;
            if let Some(binding) = bindings.rows.iter().find(|row| {
                context.allows(row.action) && row.first == prefix && row.then == Some(stroke)
            }) {
                return Match::Action(binding.action);
            }
        }
        if let Some(binding) = bindings
            .rows
            .iter()
            .find(|row| context.allows(row.action) && row.first == stroke)
        {
            if binding.then.is_none() {
                return Match::Action(binding.action);
            }
            self.pending = Some((stroke, context, now));
            let completions: Vec<_> = bindings
                .rows
                .iter()
                .filter(|row| context.allows(row.action) && row.first == stroke)
                .filter_map(|row| {
                    row.then
                        .map(|then| format!("{} {}", then.label(), row.action.id()))
                })
                .take(6)
                .collect();
            self.hint = Some(format!(
                "{} then {} · Esc cancel",
                stroke.label(),
                completions.join(" · ")
            ));
            return Match::Consumed;
        }
        Match::Pass
    }
}

/// Every action with its binding and slash command, then the slash aliases.
pub fn help(bindings: &Bindings) -> Vec<String> {
    let mut rows = vec!["ACTIONS AND SHORTCUTS".into()];
    rows.extend(crate::action_spec::SPECS.iter().map(|s| {
        let command = s.slash.map(|name| format!("/{name}")).unwrap_or_default();
        format!(
            "{}{}{} — {}",
            bindings.label(s.action),
            if !command.is_empty() { " · " } else { "" },
            command,
            s.title
        )
    }));
    rows.push("Slash aliases:".into());
    rows.extend(
        crate::action_spec::ALIASES
            .iter()
            .map(|(alias, target)| format!("/{alias} → /{target}")),
    );
    rows.push(format!(
        "{} shows actions available in the current session; type to search.",
        bindings.label(Action::Palette)
    ));
    rows
}

#[cfg(test)]
mod tests;
