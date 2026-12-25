//! Copyright 2025 OpenAI.
//! Apache-2.0. Modified by Grapt: existing resolved backend location,
//! bounded output/files/deadline, process-tree cleanup and staged changes.
use std::path::{Component, Path};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use grapt_api::wire::{
    ApplicationFuture, InvalidRequestErrorDto, ProjectCurrentLocationQueryDto,
    WorkspaceDiffResponseDto,
};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::application::support::{decode, invalid};
use crate::application::CatalogProjection;
use crate::locations;

mod plan;
pub(crate) use plan::inspect_git;

const MAX_DIFF_BYTES: usize = grapt_api::wire::MAX_WORKSPACE_DIFF_BYTES;
const MAX_UNTRACKED_FILES: usize = 128;
const MAX_FILTER_DRIVERS: usize = 64;
const DIFF_DEADLINE: Duration = Duration::from_secs(10);
/// Combined budget across location discovery and diff snapshot, strictly below
/// the client's 30 s request allowance.
const REQUEST_DEADLINE: Duration = Duration::from_secs(25);
const NULL_DEVICE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

pub(crate) fn response(
    catalog: Arc<CatalogProjection>,
    query: ProjectCurrentLocationQueryDto,
) -> ApplicationFuture<WorkspaceDiffResponseDto, InvalidRequestErrorDto> {
    Box::pin(async move {
        let end = tokio::time::Instant::now() + REQUEST_DEADLINE;
        let location = locations::resolve(&catalog, &query)
            .await
            .map_err(invalid)?;
        let left = end
            .saturating_duration_since(tokio::time::Instant::now())
            .min(DIFF_DEADLINE);
        let result = tokio::time::timeout(left, snapshot(Path::new(&location.directory)))
            .await.map_err(|_| invalid("Workspace diff deadline exceeded; try again or inspect the repository with Git."))?
            .map_err(invalid)?;
        decode(json!({"location":location.wire(), "data":{"isGit":result.0,"text":result.1}}))
            .map_err(invalid)
    })
}

#[derive(Debug, thiserror::Error)]
enum WorkspaceDiffError {
    #[error("{0}")]
    Location(#[from] locations::LocationError),
    #[error("{0}")]
    Git(#[from] GitInspectionError),
    #[error("Git root is not UTF-8")]
    RootEncoding(#[source] std::string::FromUtf8Error),
    #[error("Git root is unreadable: {0}")]
    RootUnreadable(#[source] std::io::Error),
    #[error("Git worktree is unreadable: {0}")]
    WorktreeUnreadable(#[source] std::io::Error),
    #[error("Git worktree differs from the selected repository root.")]
    WorktreeMismatch,
    #[error("An untracked path is not UTF-8.")]
    UntrackedPathEncoding(#[source] std::str::Utf8Error),
    #[error("An untracked path is outside the selected repository.")]
    UntrackedPathOutsideRepository,
    #[error("Workspace diff exceeds 128 untracked files; inspect the repository with Git.")]
    UntrackedFilesBound,
    #[error("Workspace diff exceeds 128 KiB; inspect the repository with Git.")]
    DiffSizeBound,
    #[error("Git diff output is not UTF-8.")]
    OutputEncoding(#[source] std::str::Utf8Error),
}

async fn snapshot(directory: &Path) -> Result<(bool, String), WorkspaceDiffError> {
    let Some(root) = locations::repository_root(directory)? else {
        return Ok((false, String::new()));
    };
    // A repository's core.worktree must not redirect this read to another tree.
    let (_, actual_root) = git(
        root,
        &["rev-parse", "--show-toplevel"],
        &[],
        MAX_DIFF_BYTES,
        false,
        GitScope::Discover,
    )
    .await?;
    let actual_root = String::from_utf8(actual_root).map_err(WorkspaceDiffError::RootEncoding)?;
    let expected = root
        .canonicalize()
        .map_err(WorkspaceDiffError::RootUnreadable)?;
    let actual = Path::new(actual_root.trim_end_matches(['\r', '\n']))
        .canonicalize()
        .map_err(WorkspaceDiffError::WorktreeUnreadable)?;
    if expected != actual {
        return Err(WorkspaceDiffError::WorktreeMismatch);
    }

    let filters = filter_overrides(root).await?;
    let base = [
        "diff",
        "--no-textconv",
        "--no-ext-diff",
        "--submodule=short",
        "--ignore-submodules=dirty",
        "--no-color",
        "--no-renames",
    ];
    let mut text = String::new();
    for (title, cached) in [("STAGED", true), ("UNSTAGED", false)] {
        let mut args = base.to_vec();
        if cached {
            args.push("--cached");
        }
        args.push("--");
        let (_, output) = git(
            root,
            &args,
            &filters,
            remaining(&text)?,
            false,
            GitScope::Discover,
        )
        .await?;
        append(&mut text, title, &output)?;
    }
    // NUL separation preserves spaces, newlines and leading dashes in filenames.
    let (_, paths) = git(
        root,
        &["ls-files", "--others", "--exclude-standard", "-z"],
        &filters,
        MAX_DIFF_BYTES,
        false,
        GitScope::Discover,
    )
    .await?;
    for path in untracked_paths(&paths)? {
        let path = std::str::from_utf8(path).map_err(WorkspaceDiffError::UntrackedPathEncoding)?;
        if path.len() > 4096
            || Path::new(path)
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err(WorkspaceDiffError::UntrackedPathOutsideRepository);
        }
        let mut args = base.to_vec();
        args.extend(["--no-index", "--", NULL_DEVICE, path]);
        let (_, output) = git(
            root,
            &args,
            &filters,
            remaining(&text)?,
            true,
            GitScope::Discover,
        )
        .await?;
        append(&mut text, "UNTRACKED", &output)?;
    }
    Ok((true, text))
}

fn untracked_paths(paths: &[u8]) -> Result<impl Iterator<Item = &[u8]>, WorkspaceDiffError> {
    let paths = paths
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty());
    // Decide the file bound before generating any per-file diffs. Besides
    // avoiding wasted subprocesses, this keeps the resource limit separate
    // from the response's wall-clock deadline.
    if paths.clone().take(MAX_UNTRACKED_FILES + 1).count() > MAX_UNTRACKED_FILES {
        return Err(WorkspaceDiffError::UntrackedFilesBound);
    }
    Ok(paths)
}

fn remaining(text: &str) -> Result<usize, WorkspaceDiffError> {
    MAX_DIFF_BYTES
        .checked_sub(text.len())
        .filter(|left| *left > 0)
        .ok_or(WorkspaceDiffError::DiffSizeBound)
}
fn append(text: &mut String, title: &str, bytes: &[u8]) -> Result<(), WorkspaceDiffError> {
    if bytes.is_empty() {
        return Ok(());
    }
    let output = std::str::from_utf8(bytes).map_err(WorkspaceDiffError::OutputEncoding)?;
    let separator = format!("{title}\n");
    if text
        .len()
        .saturating_add(separator.len())
        .saturating_add(output.len())
        > MAX_DIFF_BYTES
    {
        return Err(WorkspaceDiffError::DiffSizeBound);
    }
    text.push_str(&separator);
    text.push_str(output);
    if !text.ends_with('\n') {
        if text.len() == MAX_DIFF_BYTES {
            return Err(WorkspaceDiffError::DiffSizeBound);
        }
        text.push('\n');
    }
    Ok(())
}

async fn filter_overrides(root: &Path) -> Result<Vec<(String, String)>, GitInspectionError> {
    let (code, keys) = git(
        root,
        &[
            "config",
            "--null",
            "--name-only",
            "--get-regexp",
            r"^filter\..*\.(clean|process)$",
        ],
        &[],
        MAX_DIFF_BYTES,
        true,
        GitScope::Discover,
    )
    .await?;
    if code == 1 {
        return Ok(Vec::new());
    }
    let mut drivers = std::collections::BTreeSet::new();
    for key in keys.split(|byte| *byte == 0).filter(|key| !key.is_empty()) {
        let key = std::str::from_utf8(key).map_err(GitInspectionError::FilterEncoding)?;
        let driver = key
            .strip_suffix(".clean")
            .or_else(|| key.strip_suffix(".process"))
            .ok_or(GitInspectionError::FilterKey)?;
        if driver.len() > 4096 {
            return Err(GitInspectionError::FilterKeyBound);
        }
        drivers.insert(driver.to_owned());
        if drivers.len() > MAX_FILTER_DRIVERS {
            return Err(GitInspectionError::FilterCountBound);
        }
    }
    Ok(drivers
        .into_iter()
        .flat_map(|driver| {
            [
                (format!("{driver}.clean"), String::new()),
                (format!("{driver}.process"), String::new()),
                (format!("{driver}.required"), "false".to_owned()),
            ]
        })
        .collect())
}

async fn read(stream: impl AsyncRead + Unpin, cap: usize) -> Result<Vec<u8>, GitInspectionError> {
    let mut bytes = Vec::new();
    stream
        .take(cap as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(GitInspectionError::Read)?;
    if bytes.len() > cap {
        return Err(GitInspectionError::OutputBound {
            cap,
            guidance: if cap == MAX_DIFF_BYTES {
                "Git diff exceeds 128 KiB; inspect the repository with Git."
            } else {
                "Git output exceeds its read bound; inspect the repository with Git."
            },
        });
    }
    Ok(bytes)
}

#[derive(Clone, Copy)]
enum GitScope<'a> {
    Discover,
    Metadata {
        binary: &'a Path,
        layout: &'a grapt_worktree::InspectionLayout,
    },
    Isolated {
        binary: &'a Path,
        scratch: &'a Path,
        objects: &'a Path,
    },
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum GitInspectionError {
    #[error("Git inspection exceeded its deadline")]
    Deadline(#[from] tokio::time::error::Elapsed),
    #[error("Git inspection worker failed: {0}")]
    Worker(#[from] tokio::task::JoinError),
    #[error("Git executable is unavailable: {0}")]
    Environment(#[from] super::shell_environment::EnvironmentError),
    #[error("Git repository metadata is unavailable: {0}")]
    Layout(#[from] grapt_worktree::WorktreeError),
    #[error("Could not prepare isolated Git metadata: {0}")]
    Scratch(#[from] std::io::Error),
    #[error("Git returned invalid HEAD metadata")]
    Head,
    #[error("Git object format is unsupported")]
    ObjectFormat,
    #[error("Git filter configuration is not UTF-8.")]
    FilterEncoding(#[source] std::str::Utf8Error),
    #[error("Git filter configuration has an unexpected key.")]
    FilterKey,
    #[error("Git filter key exceeds its byte bound.")]
    FilterKeyBound,
    #[error("Git filter configuration exceeds 64 drivers.")]
    FilterCountBound,
    #[error("Git output read failed: {0}")]
    Read(#[source] std::io::Error),
    #[error("{guidance} (read bound {cap} bytes)")]
    OutputBound { cap: usize, guidance: &'static str },
    #[error("Git process containment failed: {0}")]
    Containment(#[source] processkit::Error),
    #[error("Git could not start: {0}")]
    Spawn(#[source] processkit::Error),
    #[error("Git wait failed: {0}")]
    Wait(#[source] std::io::Error),
    #[error("Git {0} is absent.")]
    Pipe(&'static str),
    #[error("Git terminated without an exit code.")]
    NoExitCode,
    #[error("Git {operation} failed ({code}): {stderr}")]
    Exit {
        operation: &'static str,
        code: i32,
        stderr: String,
    },
}

impl From<GitInspectionError> for String {
    fn from(error: GitInspectionError) -> Self {
        error.to_string()
    }
}

async fn git(
    root: &Path,
    args: &[&str],
    filters: &[(String, String)],
    cap: usize,
    allow_one: bool,
    scope: GitScope<'_>,
) -> Result<(i32, Vec<u8>), GitInspectionError> {
    let mut command = git_command(root, scope)?;
    command
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_ASKPASS", "")
        .env("SSH_ASKPASS", "")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .env("GIT_CONFIG_COUNT", filters.len().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Env entries handle filter names containing '=' without argv ambiguity.
    for (index, (key, value)) in filters.iter().enumerate() {
        command
            .env(format!("GIT_CONFIG_KEY_{index}"), key)
            .env(format!("GIT_CONFIG_VALUE_{index}"), value);
    }
    let group = processkit::ProcessGroup::new().map_err(GitInspectionError::Containment)?;
    let mut child = group.spawn(command).map_err(GitInspectionError::Spawn)?;
    let stdout = child
        .stdout
        .take()
        .ok_or(GitInspectionError::Pipe("stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or(GitInspectionError::Pipe("stderr"))?;
    let (out, err, status) = tokio::try_join!(read(stdout, cap), read(stderr, 16 * 1024), async {
        child.wait().await.map_err(GitInspectionError::Wait)
    })?;
    let code = status.code().ok_or(GitInspectionError::NoExitCode)?;
    let expected_absence =
        allow_one && code == 1 && (matches!(scope, GitScope::Discover) || err.is_empty());
    if code != 0 && !expected_absence {
        let operation = match scope {
            GitScope::Discover => "diff",
            GitScope::Metadata { .. } => "metadata lookup",
            GitScope::Isolated { .. } => "inspection",
        };
        return Err(GitInspectionError::Exit {
            operation,
            code,
            stderr: String::from_utf8_lossy(&err).into_owned(),
        });
    }
    Ok((code, out))
}

fn git_command(
    root: &Path,
    scope: GitScope<'_>,
) -> Result<tokio::process::Command, GitInspectionError> {
    let program = match scope {
        GitScope::Discover => Path::new("git"),
        GitScope::Metadata { binary, .. } | GitScope::Isolated { binary, .. } => binary,
    };
    let mut command = tokio::process::Command::new(program);
    command.env_clear();
    super::shell_environment::allow_shell_environment(&mut command)?;
    command.current_dir(root).args([
        "-c",
        "safe.bareRepository=explicit",
        "-c",
        "core.fsmonitor=false",
        "-c",
        &format!("core.hooksPath={NULL_DEVICE}"),
        "--no-pager",
    ]);
    match scope {
        GitScope::Discover => {
            for key in [
                "PATH",
                "HOME",
                "USERPROFILE",
                "XDG_CONFIG_HOME",
                "GIT_CONFIG_GLOBAL",
                "GIT_CONFIG_SYSTEM",
            ] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
        }
        GitScope::Metadata { layout, .. } => {
            command
                .env(
                    "GIT_DIR",
                    grapt_worktree::git_process_path(&layout.git_dir)?.as_ref(),
                )
                .env(
                    "GIT_COMMON_DIR",
                    grapt_worktree::git_process_path(&layout.common_dir)?.as_ref(),
                );
        }
        GitScope::Isolated {
            scratch, objects, ..
        } => {
            command
                .env(
                    "GIT_DIR",
                    grapt_worktree::git_process_path(scratch)?.as_ref(),
                )
                .env(
                    "GIT_OBJECT_DIRECTORY",
                    grapt_worktree::git_process_path(objects)?.as_ref(),
                );
        }
    }
    if !matches!(scope, GitScope::Discover) {
        command
            .env(
                "GIT_WORK_TREE",
                grapt_worktree::git_process_path(root)?.as_ref(),
            )
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", NULL_DEVICE)
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "");
    }
    Ok(command)
}

#[cfg(test)]
mod tests;
