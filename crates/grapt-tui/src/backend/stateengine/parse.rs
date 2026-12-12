//! StateEngine's JSON reports, read leniently: a row missing a field it
//! needs is skipped, and a field StateEngine could not read stays unknown
//! instead of becoming zero.
use serde_json::Value;
use std::path::{Path, PathBuf};

/// One registered project, from `se status --all --json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProjectRow {
    pub id: String,
    pub name: String,
    /// Absent when StateEngine could not read where the project lives.
    pub root: Option<String>,
    /// Unknown when the project's status read failed.
    pub agents_running: Option<u64>,
    pub owner_unread: Option<u64>,
    /// How many errors StateEngine reported reading this project.
    pub errors: usize,
}

/// One seat of the active project, from `se status --project <id> --json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Seat {
    pub id: String,
    pub name: String,
    pub role: Option<String>,
    /// The harness: `claude`, `codex`, `grapt`, or another StateEngine names.
    pub provider: String,
    pub model: Option<String>,
    pub activity: SeatActivity,
}

/// What a seat is doing, from its session state and its provider's turns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SeatActivity {
    Working,
    /// Interrupted, failed, or waiting for its provider's login.
    Attention,
    Idle,
    Starting,
    Stopping,
    Stopped,
    /// Running, but no turn observation settled what it is doing.
    Unknown,
}

impl SeatActivity {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Attention => "needs attention",
            Self::Idle => "idle",
            Self::Starting => "starting",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
            Self::Unknown => "running",
        }
    }

    /// Whether the seat holds a live session that `se stop` can end.
    pub(crate) fn live(self) -> bool {
        match self {
            Self::Working | Self::Attention | Self::Idle | Self::Starting | Self::Unknown => true,
            Self::Stopping | Self::Stopped => false,
        }
    }
}

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn items<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(|page| page.get("items"))
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// An identifier safe to pass as one `se` argument: never an option.
pub(crate) fn plain_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('-')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub(super) fn projects(report: &Value) -> Vec<ProjectRow> {
    items(report, "projects")
        .iter()
        .filter_map(|row| {
            Some(ProjectRow {
                id: text(row, "id").filter(|id| plain_id(id))?,
                name: text(row, "name")?,
                root: text(row, "root"),
                agents_running: row.get("agents_running").and_then(Value::as_u64),
                owner_unread: row.get("owner_unread").and_then(Value::as_u64),
                errors: row
                    .get("errors")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len),
            })
        })
        .collect()
}

pub(super) fn seats(report: &Value) -> Vec<Seat> {
    items(report, "agents")
        .iter()
        .filter_map(|row| {
            Some(Seat {
                id: text(row, "id").filter(|id| plain_id(id))?,
                name: text(row, "name")?,
                role: text(row, "role"),
                provider: text(row, "provider").unwrap_or_else(|| "unknown".to_owned()),
                model: text(row, "model"),
                activity: activity(row),
            })
        })
        .collect()
}

fn activity(row: &Value) -> SeatActivity {
    let session = row
        .get("session")
        .and_then(|session| text(session, "state"));
    match session.as_deref() {
        Some("stopped" | "never-launched") => return SeatActivity::Stopped,
        Some("starting") => return SeatActivity::Starting,
        Some("stopping") => return SeatActivity::Stopping,
        Some("running") => {}
        _ => return SeatActivity::Unknown,
    }
    let observed = row
        .get("provider_activity")
        .filter(|read| read.get("state").and_then(Value::as_str) == Some("present"))
        .and_then(|read| read.get("value"))
        .and_then(|value| text(value, "activity"));
    match observed.as_deref() {
        Some(
            "awaiting-provider" | "waiting" | "retrying-authentication" | "working" | "cancelling",
        ) => SeatActivity::Working,
        Some("interrupted" | "failed" | "authentication-required") => SeatActivity::Attention,
        Some("turn-completed" | "idle") => SeatActivity::Idle,
        _ => SeatActivity::Unknown,
    }
}

fn normalized(path: &str) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path))
}

/// The registered project whose root holds `directory`, the deepest when
/// roots nest. Paths compare by whole components after resolving links.
pub(super) fn owning(projects: &[ProjectRow], directory: &str) -> Option<ProjectRow> {
    let directory = normalized(directory);
    projects
        .iter()
        .filter_map(|project| {
            let root = normalized(project.root.as_deref()?);
            directory
                .starts_with(&root)
                .then(|| (Path::new(&root).components().count(), project))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, project)| project.clone())
}
