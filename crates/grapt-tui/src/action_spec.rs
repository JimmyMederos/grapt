//! Static action vocabulary, shortcut specs, and slash aliases.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Palette,
    Connect,
    Sessions,
    Settings,
    SessionSlot(u8),
    Models,
    Agents,
    Projects,
    Checkpoints,
    Usage,
    /// F4 opened on one of its tabs.
    Report(crate::usage_report::Tab),
    Theme,
    Questions,
    /// The newest reply, whole, to the clipboard.
    CopyReply,
    Help,
    Editor,
    Vim,
    Quit,
}

impl Action {
    pub fn id(self) -> &'static str {
        match self {
            Self::Palette => "palette",
            Self::Connect => "connect",
            Self::Sessions => "sessions",
            Self::Settings => "settings",
            Self::SessionSlot(slot) => [
                "session_slot",
                "session_slot_1",
                "session_slot_2",
                "session_slot_3",
                "session_slot_4",
                "session_slot_5",
                "session_slot_6",
                "session_slot_7",
                "session_slot_8",
                "session_slot_9",
            ]
            .get(usize::from(slot))
            .copied()
            .unwrap_or("session_slot"),
            Self::Models => "models",
            Self::Agents => "agents",
            Self::Projects => "projects",
            Self::Checkpoints => "checkpoints",
            Self::Usage => "usage",
            Self::Report(tab) => match tab {
                crate::usage_report::Tab::Status => "report_status",
                crate::usage_report::Tab::Usage => "report_usage",
                crate::usage_report::Tab::Cache => "report_cache",
                crate::usage_report::Tab::Stats => "report_stats",
                crate::usage_report::Tab::Config => "report_config",
            },
            Self::Theme => "theme",
            Self::Questions => "questions",
            Self::CopyReply => "copy_reply",
            Self::Help => "help",
            Self::Editor => "editor",
            Self::Vim => "vim",
            Self::Quit => "quit",
        }
    }
}

pub struct Spec {
    pub action: Action,
    pub title: &'static str,
    pub slash: Option<&'static str>,
    pub key: Option<KeyCode>,
    pub modifiers: KeyModifiers,
}

macro_rules! spec {
    ($action:ident, $title:literal, $slash:expr, $key:expr, $mods:ident) => {
        Spec {
            action: Action::$action,
            title: $title,
            slash: $slash,
            key: $key,
            modifiers: KeyModifiers::$mods,
        }
    };
}

pub const SPECS: &[Spec] = &[
    spec!(
        Palette,
        "Command palette",
        Some("palette"),
        Some(KeyCode::Char('p')),
        CONTROL
    ),
    spec!(
        Connect,
        "Connect providers",
        Some("connect"),
        Some(KeyCode::Char('a')),
        CONTROL
    ),
    spec!(Sessions, "Switch session", Some("resume"), None, NONE),
    spec!(
        Projects,
        "StateEngine projects",
        Some("projects"),
        None,
        NONE
    ),
    spec!(
        Settings,
        "Settings and preferences",
        Some("settings"),
        None,
        NONE
    ),
    spec!(
        Models,
        "Choose model and effort",
        Some("model"),
        Some(KeyCode::F(3)),
        NONE
    ),
    spec!(
        Agents,
        "Choose agent",
        Some("agents"),
        Some(KeyCode::F(7)),
        NONE
    ),
    spec!(
        Checkpoints,
        "Rewind or undo to an earlier prompt",
        Some("checkpoints"),
        None,
        NONE
    ),
    spec!(
        Usage,
        "Session status and usage",
        Some("status"),
        Some(KeyCode::F(4)),
        NONE
    ),
    Spec {
        action: Action::Report(crate::usage_report::Tab::Usage),
        title: "Estimated API cost and tokens",
        slash: Some("usage"),
        key: None,
        modifiers: KeyModifiers::NONE,
    },
    Spec {
        action: Action::Report(crate::usage_report::Tab::Cache),
        title: "Inspect cache reads by request",
        slash: Some("cache"),
        key: None,
        modifiers: KeyModifiers::NONE,
    },
    Spec {
        action: Action::Report(crate::usage_report::Tab::Stats),
        title: "Activity on this device",
        slash: Some("stats"),
        key: None,
        modifiers: KeyModifiers::NONE,
    },
    Spec {
        action: Action::Report(crate::usage_report::Tab::Config),
        title: "Search preferences",
        slash: Some("config"),
        key: None,
        modifiers: KeyModifiers::NONE,
    },
    spec!(
        Theme,
        "Switch light/dark theme",
        None,
        Some(KeyCode::F(2)),
        NONE
    ),
    spec!(
        Questions,
        "Answer pending questions",
        None,
        Some(KeyCode::F(6)),
        NONE
    ),
    spec!(CopyReply, "Copy last response", Some("copy"), None, NONE),
    spec!(
        Help,
        "Help and shortcuts",
        Some("help"),
        Some(KeyCode::F(1)),
        NONE
    ),
    spec!(
        Editor,
        "Edit draft in $VISUAL or $EDITOR",
        None,
        Some(KeyCode::Char('g')),
        CONTROL
    ),
    spec!(Vim, "Toggle Vim modal keys", Some("vim"), None, NONE),
    spec!(Quit, "Quit Grapt", Some("quit"), None, NONE),
    Spec {
        action: Action::SessionSlot(1),
        title: "Pinned session 1",
        slash: None,
        key: None,
        modifiers: KeyModifiers::NONE,
    },
    Spec {
        action: Action::SessionSlot(2),
        title: "Pinned session 2",
        slash: None,
        key: None,
        modifiers: KeyModifiers::NONE,
    },
    Spec {
        action: Action::SessionSlot(3),
        title: "Pinned session 3",
        slash: None,
        key: None,
        modifiers: KeyModifiers::NONE,
    },
    Spec {
        action: Action::SessionSlot(4),
        title: "Pinned session 4",
        slash: None,
        key: None,
        modifiers: KeyModifiers::NONE,
    },
    Spec {
        action: Action::SessionSlot(5),
        title: "Pinned session 5",
        slash: None,
        key: None,
        modifiers: KeyModifiers::NONE,
    },
    Spec {
        action: Action::SessionSlot(6),
        title: "Pinned session 6",
        slash: None,
        key: None,
        modifiers: KeyModifiers::NONE,
    },
    Spec {
        action: Action::SessionSlot(7),
        title: "Pinned session 7",
        slash: None,
        key: None,
        modifiers: KeyModifiers::NONE,
    },
    Spec {
        action: Action::SessionSlot(8),
        title: "Pinned session 8",
        slash: None,
        key: None,
        modifiers: KeyModifiers::NONE,
    },
    Spec {
        action: Action::SessionSlot(9),
        title: "Pinned session 9",
        slash: None,
        key: None,
        modifiers: KeyModifiers::NONE,
    },
];

pub const ALIASES: &[(&str, &str)] = &[
    ("sessions", "resume"),
    ("continue", "resume"),
    ("models", "model"),
    ("mo", "model"),
    ("variants", "effort"),
    ("preset", "permissions"),
    ("trust", "permissions"),
    ("summarize", "compact"),
    ("exit", "quit"),
    ("q", "quit"),
];

pub fn key(key: KeyEvent) -> Option<Action> {
    SPECS
        .iter()
        .find(|s| s.key == Some(key.code) && s.modifiers == key.modifiers)
        .map(|s| s.action)
}

pub fn canonical(text: &str) -> Option<String> {
    let command = text.trim().strip_prefix('/')?;
    let (name, suffix) = command
        .find(char::is_whitespace)
        .map_or((command, ""), |i| (&command[..i], &command[i..]));
    let (_, target) = ALIASES.iter().find(|(alias, _)| *alias == name)?;
    Some(format!("/{target}{suffix}"))
}

pub fn slash(text: &str) -> Option<Action> {
    let normalized = canonical(text);
    let name = normalized
        .as_deref()
        .unwrap_or(text)
        .trim()
        .strip_prefix('/')?;
    if name == "effort" {
        return Some(Action::Models);
    }
    // A bare `/rewind` chooses its prompt; `/rewind <n>` still runs directly.
    if name == "rewind" {
        return Some(Action::Checkpoints);
    }
    SPECS
        .iter()
        .find(|s| s.slash == Some(name) && s.action != Action::Usage)
        .map(|s| s.action)
}

pub fn command_name(row: &grapt_client::wire::CommandTemplate) -> String {
    if !ALIASES.iter().any(|(alias, _)| *alias == row.name)
        && !SPECS
            .iter()
            .any(|spec| spec.slash == Some(row.name.as_str()))
    {
        return row.name.clone();
    }
    let prefix = match row.origin {
        grapt_client::wire::CommandOrigin::User => "user",
        grapt_client::wire::CommandOrigin::Project => "project",
        _ => return row.name.clone(),
    };
    format!("{prefix}:{}", row.name)
}
pub fn names(spec: &Spec) -> String {
    let mut names = spec
        .slash
        .into_iter()
        .map(|s| format!("/{s}"))
        .collect::<Vec<_>>();
    if spec.action == Action::Models {
        names.push("/effort".into());
    }
    names.extend(
        ALIASES
            .iter()
            .filter(|(_, target)| {
                spec.slash == Some(*target)
                    || (spec.action == Action::Models && *target == "effort")
            })
            .map(|(alias, _)| format!("/{alias}")),
    );
    names.join(" ")
}
pub fn group(action: Action) -> &'static str {
    match action {
        Action::Sessions
        | Action::SessionSlot(_)
        | Action::Usage
        | Action::Report(_)
        | Action::Questions
        | Action::CopyReply
        | Action::Checkpoints
        | Action::Projects => "Session",
        Action::Models | Action::Agents => "Agent",
        Action::Connect => "Integrations",
        _ => "System",
    }
}
