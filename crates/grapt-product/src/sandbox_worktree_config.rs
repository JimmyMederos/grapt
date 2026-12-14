//! Windows Git compatibility preflight. Detection is read-only; only a native
//! user-consent route may create the missing file, outside process containment.
//! Git probes reuse the bounded discovery adapter.
//! Copyright 2025 OpenAI. Apache-2.0; see licenses/openai-codex/
use std::path::{Path, PathBuf};

use grapt_api::wire::SessionLookupApplicationError;
use grapt_types::SessionId;
use serde_json::json;

use crate::wire_dto::{decode, invalid};
use crate::{locations, sandbox_worktree_notices::SandboxWorktreeNotices};

pub(crate) const WARNING: &str = "Windows sandbox Git worktree config warning: extensions.worktreeConfig=true needs a config.worktree file, but it is missing. The sandbox will not create it and Git may fail with Permission denied. Create an empty config.worktree outside the sandbox yourself (find its path with git rev-parse --git-path config.worktree), or preview /sandbox worktree-config and explicitly consent with /sandbox worktree-config create confirm. The deny policy is unchanged.";

/// Whether Windows sandbox isolation is enabled for a session root.
pub(crate) enum WindowsSandboxCheck {
    Disabled,
    Enabled,
    Unavailable(String),
}

/// Ask Git, rather than parsing config syntax, includes, booleans or worktree
/// pointers ourselves. No hooks, shell source, network or mutating Git command.
async fn missing(root: &Path) -> Result<Option<PathBuf>, String> {
    if locations::repository_root(root)?.is_none() {
        return Ok(None);
    }
    let (status, value) = locations::git(
        root,
        &["config", "--bool", "--get", "extensions.worktreeConfig"],
    )
    .await?;
    if status == 1 || (status == 0 && value.trim() == "false") {
        return Ok(None);
    }
    if status != 0 || value.trim() != "true" {
        return Err("Git worktreeConfig setting could not be read".into());
    }
    let (status, raw) = locations::git(
        root,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "config.worktree",
        ],
    )
    .await?;
    let raw = raw.trim_end_matches(['\r', '\n']);
    if status != 0 || raw.is_empty() || raw.len() > 4096 || raw.chars().any(char::is_control) {
        return Err("Git config.worktree path is invalid".into());
    }
    let path = PathBuf::from(raw);
    if !path.is_absolute() || path.file_name() != Some(std::ffi::OsStr::new("config.worktree")) {
        return Err("Git config.worktree path is not absolute".into());
    }
    let parent = path
        .parent()
        .ok_or("Git config.worktree has no directory")?;
    let parent = std::fs::canonicalize(parent)
        .map_err(|_| "Git config.worktree directory is unavailable")?;
    let path = parent.join("config.worktree");
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Some(path)),
        Ok(metadata) if metadata.is_file() && !metadata.is_symlink() => Ok(None),
        Ok(_) => Err("Git config.worktree is not a regular file".into()),
        Err(_) => Err("Git config.worktree could not be checked".into()),
    }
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
        report_failure(session, &error);
    }
}

fn notice_text(inspection: Result<Option<PathBuf>, String>) -> Option<String> {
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
    let inspection = inspect_with(root, sandbox).await;
    let recorded = match writer_ready {
        Ok(()) => notices.record(session, notice_text(inspection)).await,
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
) -> Result<Option<PathBuf>, String> {
    match sandbox {
        WindowsSandboxCheck::Disabled => Ok(None),
        WindowsSandboxCheck::Unavailable(error) => Err(error),
        WindowsSandboxCheck::Enabled => missing(root).await,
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
) -> Result<(), String> {
    let value = serde_json::to_value(request).map_err(|e| e.to_string())?;
    if value["consent"].as_bool() != Some(true) {
        return Err(
            "Creating config.worktree outside the sandbox requires explicit consent".into(),
        );
    }
    let path = missing(root)
        .await?
        .ok_or("No missing config.worktree to create; preview again")?;
    if path.to_str() != value["path"].as_str() {
        return Err("Git config.worktree path changed; preview again before consenting".into());
    }
    // Never create parent directories, truncate an existing file or follow a
    // pre-existing leaf symlink. No model tool calls this user-consent route.
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .and_then(|file| file.sync_all())
        .map_err(|e| format!("Could not create empty config.worktree outside the sandbox: {e}"))?;
    if missing(root).await?.is_some() {
        return Err(
            "config.worktree is still missing after creation; re-check the repository".into(),
        );
    }
    Ok(())
}

#[cfg(test)]
#[path = "sandbox_worktree_config_tests.rs"]
mod tests;
