//! Windows Git compatibility preflight. Detection is read-only; only a native
//! user-consent route may create the missing file, outside process containment.
//! Git probes reuse the bounded discovery adapter.
//! Copyright 2025 OpenAI. Apache-2.0; see licenses/openai-codex/
use std::path::{Path, PathBuf};
use std::time::Duration;

use grapt_api::wire::SessionLookupApplicationError;
use grapt_types::SessionId;
use serde_json::json;

use crate::wire_dto::{decode, invalid};
use crate::{locations, sandbox_worktree_notices::SandboxWorktreeNotices};

/// Advisory worktree-config checks run on session creation and before Windows
/// sandboxed commands, so both Git probes share a short total budget.
pub(crate) const CHECK_DEADLINE: Duration = Duration::from_secs(3);

pub(crate) const WARNING: &str = "Windows sandbox Git worktree config warning: extensions.worktreeConfig=true needs a config.worktree file, but it is missing. The sandbox will not create it and Git may fail with Permission denied. Create an empty config.worktree outside the sandbox yourself (find its path with git rev-parse --git-path config.worktree), or preview /sandbox worktree-config and explicitly consent with /sandbox worktree-config create confirm. The deny policy is unchanged.";

/// Whether Windows sandbox isolation is enabled for a session root.
pub(crate) enum WindowsSandboxCheck {
    Disabled,
    Enabled,
    Unavailable(String),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum WorktreeConfigError {
    #[error("{0}")]
    Location(#[from] locations::LocationError),
    #[error("{0}")]
    Git(#[from] locations::GitDiscoveryError),
    #[error("Git worktreeConfig setting could not be read")]
    UnreadableSetting,
    #[error("Git config.worktree path is invalid")]
    InvalidPath,
    #[error("Git config.worktree path is not absolute")]
    NonAbsolutePath,
    #[error("Git config.worktree has no directory")]
    MissingParent,
    #[error("Git config.worktree directory is unavailable")]
    UnavailableParent(#[source] std::io::Error),
    #[error("Git config.worktree is not a regular file")]
    NotRegularFile,
    #[error("Git config.worktree could not be checked")]
    UnreadableMetadata(#[source] std::io::Error),
    #[error("{0}")]
    SandboxUnavailable(String),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CreateWorktreeConfigError {
    #[error("{0}")]
    EncodeRequest(#[from] serde_json::Error),
    #[error("Creating config.worktree outside the sandbox requires explicit consent")]
    MissingConsent,
    #[error("{0}")]
    Inspect(#[from] WorktreeConfigError),
    #[error("No missing config.worktree to create; preview again")]
    NotMissing,
    #[error("Git config.worktree path changed; preview again before consenting")]
    PathChanged,
    #[error("Could not create empty config.worktree outside the sandbox: {0}")]
    Create(#[source] std::io::Error),
    #[error("config.worktree is still missing after creation; re-check the repository")]
    StillMissing,
}

/// Ask Git, rather than parsing config syntax, includes, booleans or worktree
/// pointers ourselves. No hooks, shell source, network or mutating Git command.
fn remaining(end: tokio::time::Instant) -> Result<Duration, locations::GitDiscoveryError> {
    let left = end.saturating_duration_since(tokio::time::Instant::now());
    if left.is_zero() {
        Err(locations::GitDiscoveryError::Deadline)
    } else {
        Ok(left)
    }
}

async fn missing(root: &Path) -> Result<Option<PathBuf>, WorktreeConfigError> {
    missing_within(root, CHECK_DEADLINE).await
}

async fn missing_within(
    root: &Path,
    deadline: Duration,
) -> Result<Option<PathBuf>, WorktreeConfigError> {
    let end = tokio::time::Instant::now() + deadline;
    tokio::time::timeout_at(end, async {
        if locations::repository_root(root)?.is_none() {
            return Ok(None);
        }
        let (status, value) = locations::git_within(
            root,
            &["config", "--bool", "--get", "extensions.worktreeConfig"],
            remaining(end)?,
        )
        .await?;
        if status == 1 || (status == 0 && value.trim() == "false") {
            return Ok(None);
        }
        if status != 0 || value.trim() != "true" {
            return Err(WorktreeConfigError::UnreadableSetting);
        }
        let (status, raw) = locations::git_within(
            root,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "config.worktree",
            ],
            remaining(end)?,
        )
        .await?;
        let raw = raw.trim_end_matches(['\r', '\n']);
        if status != 0 || raw.is_empty() || raw.len() > 4096 || raw.chars().any(char::is_control) {
            return Err(WorktreeConfigError::InvalidPath);
        }
        let path = PathBuf::from(raw);
        if !path.is_absolute() || path.file_name() != Some(std::ffi::OsStr::new("config.worktree"))
        {
            return Err(WorktreeConfigError::NonAbsolutePath);
        }
        let parent = path.parent().ok_or(WorktreeConfigError::MissingParent)?;
        let parent =
            std::fs::canonicalize(parent).map_err(WorktreeConfigError::UnavailableParent)?;
        let path = parent.join("config.worktree");
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Some(path)),
            Ok(metadata) if metadata.is_file() && !metadata.is_symlink() => Ok(None),
            Ok(_) => Err(WorktreeConfigError::NotRegularFile),
            Err(error) => Err(WorktreeConfigError::UnreadableMetadata(error)),
        }
    })
    .await
    .map_err(|_| WorktreeConfigError::Git(locations::GitDiscoveryError::Deadline))?
}

pub(crate) async fn before_command(
    root: &Path,
    notices: &SandboxWorktreeNotices,
    session: &SessionId,
) {
    if !cfg!(windows) {
        return;
    }
    let warning = notice_text(missing(root).await);
    if let Err(error) = notices.record(session, warning).await {
        report_failure(session, &error.to_string());
    }
}

fn notice_text(inspection: Result<Option<PathBuf>, WorktreeConfigError>) -> Option<String> {
    match inspection {
        Ok(Some(_)) => Some(WARNING.to_owned()),
        Ok(None) => None,
        Err(error) => Some(format!(
            "Windows sandbox Git worktree config check unavailable: {error}"
        )),
    }
}

pub(crate) async fn observe_with(
    notices: &SandboxWorktreeNotices,
    session: &SessionId,
    root: &Path,
    sandbox: WindowsSandboxCheck,
    writer_ready: Result<(), crate::writer_refusal::WriterRefusal>,
) {
    observe_within(
        notices,
        session,
        root,
        sandbox,
        writer_ready,
        CHECK_DEADLINE,
    )
    .await;
}

pub(crate) async fn observe_within(
    notices: &SandboxWorktreeNotices,
    session: &SessionId,
    root: &Path,
    sandbox: WindowsSandboxCheck,
    writer_ready: Result<(), crate::writer_refusal::WriterRefusal>,
    deadline: Duration,
) {
    let inspection = inspect_within(root, sandbox, deadline).await;
    let recorded = match writer_ready {
        Ok(()) => notices
            .record(session, notice_text(inspection))
            .await
            .map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    if let Err(error) = recorded {
        report_failure(session, &error);
    }
}

fn report_failure(session: &SessionId, error: &str) {
    crate::diagnostics::report(format!(
        "session {session}: sandbox worktree config warning could not be recorded: {error}"
    ));
}

pub(crate) async fn inspect_with(
    root: &Path,
    sandbox: WindowsSandboxCheck,
) -> Result<Option<PathBuf>, WorktreeConfigError> {
    inspect_within(root, sandbox, CHECK_DEADLINE).await
}

async fn inspect_within(
    root: &Path,
    sandbox: WindowsSandboxCheck,
    deadline: Duration,
) -> Result<Option<PathBuf>, WorktreeConfigError> {
    match sandbox {
        WindowsSandboxCheck::Disabled => Ok(None),
        WindowsSandboxCheck::Unavailable(error) => {
            Err(WorktreeConfigError::SandboxUnavailable(error))
        }
        WindowsSandboxCheck::Enabled => missing_within(root, deadline).await,
    }
}

pub(crate) fn response(
    path: Option<PathBuf>,
    text: &str,
) -> Result<grapt_api::wire::SandboxWorktreeConfigResponseDto, SessionLookupApplicationError> {
    let mut data = json!({"missing":path.is_some(), "text":text});
    if let Some(path) = path {
        data["path"] =
            json!(path
                .to_str()
                .ok_or_else(|| SessionLookupApplicationError::InvalidRequest(invalid(
                    "Git path is not UTF-8"
                )))?);
    }
    decode(json!({"data":data}))
        .map_err(|error| SessionLookupApplicationError::InvalidRequest(invalid(error)))
}

pub(crate) async fn create_missing(
    root: &Path,
    request: grapt_api::wire::SandboxWorktreeConfigRequestDto,
) -> Result<(), CreateWorktreeConfigError> {
    let value = serde_json::to_value(request)?;
    if value["consent"].as_bool() != Some(true) {
        return Err(CreateWorktreeConfigError::MissingConsent);
    }
    let path = missing(root)
        .await?
        .ok_or(CreateWorktreeConfigError::NotMissing)?;
    if path.to_str() != value["path"].as_str() {
        return Err(CreateWorktreeConfigError::PathChanged);
    }
    // Never create parent directories, truncate an existing file or follow a
    // pre-existing leaf symlink. No model tool calls this user-consent route.
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .and_then(|file| file.sync_all())
        .map_err(CreateWorktreeConfigError::Create)?;
    if missing(root).await?.is_some() {
        return Err(CreateWorktreeConfigError::StillMissing);
    }
    Ok(())
}

#[cfg(test)]
#[path = "sandbox_worktree_config_tests.rs"]
mod tests;
