//! Read-only planning is a restriction independent of the trust preset.

use grapt_types::SessionMode;

/// Sent with a typed refusal before a mutating call reaches an executor.
pub const REFUSAL: &str = "Plan mode is read-only. Present the plan to the user and wait for explicit approval to switch to implement mode.";

pub(crate) const READ_ACTIONS: &[&str] = &[
    "read",
    "read_lines",
    "list",
    "grep",
    "glob",
    "history",
    "read_history",
    "memory.read",
    "webfetch",
    "websearch",
    "list_agents",
    "request_user_input",
    "update_plan",
];

/// The existing Session selection row stores both values during planning.
/// Active sessions retain the original spelling and absence semantics.
#[derive(Debug)]
pub struct Selection<'a> {
    pub mode: SessionMode,
    pub preset: Option<&'a str>,
}

impl<'a> Selection<'a> {
    pub fn read(stored: Option<&'a str>) -> Self {
        match stored {
            Some("plan") => Self {
                mode: SessionMode::Plan,
                preset: None,
            },
            Some(value) if value.starts_with("plan:") => Self {
                mode: SessionMode::Plan,
                preset: value.strip_prefix("plan:"),
            },
            preset => Self {
                mode: SessionMode::Implement,
                preset,
            },
        }
    }

    pub fn encode(&self) -> Option<String> {
        match (self.mode, self.preset) {
            (SessionMode::Plan, Some(preset)) => Some(format!("plan:{preset}")),
            (SessionMode::Plan, None) => Some("plan".to_owned()),
            (SessionMode::Implement, preset) => preset.map(str::to_owned),
        }
    }
}

/// A fixed Git inspection. No user-supplied arguments reach a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitInspection {
    Status,
    ShortStatus,
    Diff,
    Log,
}

impl GitInspection {
    pub fn parse(command: &str) -> Option<Self> {
        match command.trim() {
            "git status" => Some(Self::Status),
            "git status --short" => Some(Self::ShortStatus),
            "git diff" => Some(Self::Diff),
            "git log" => Some(Self::Log),
            _ => None,
        }
    }
}
