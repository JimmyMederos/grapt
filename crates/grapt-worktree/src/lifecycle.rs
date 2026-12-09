// Copyright 2025 OpenAI
// SPDX-License-Identifier: Apache-2.0
// Modified by Grapt: explicit paths, backlink checks, FF-only merge, no force cleanup.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::git::{git_mutation, git_output, git_path, path_from_bytes};
use crate::WorktreeError;

/// Fast-forward the selected source repository to a linked checkout's commits.
///
/// Both working trees must be clean, including untracked files. Ignored files
/// may remain but cannot be overwritten. Divergence and local edits are refused;
/// no stash, merge commit, hooks, filters, editor, or signature helper is used.
/// Assume-unchanged/skip-worktree index entries are refused even if unmodified.
/// Registration files are read through Unix descriptors or Windows pinned handles.
pub async fn merge_back(source: &Path, checkout: &Path) -> Result<(), WorktreeError> {
    let (source, checkout) = registered(source, checkout).await?;
    clean(&source, false).await?;
    clean(&checkout, false).await?;
    let source_head = head(&source).await?;
    let checkout_head = head(&checkout).await?;
    ancestor(&source, &source_head, &checkout_head)
        .await
        .map_err(|e| {
            WorktreeError::NotStarted(format!(
                "cannot fast-forward source; rebase committed checkout work onto source first: {e}"
            ))
        })?;
    git_mutation(
        &source,
        &[
            "--work-tree=.",
            "merge",
            "--ff-only",
            "--no-squash",
            "--no-edit",
            "--no-stat",
            "--no-gpg-sign",
            "--no-verify-signatures",
            "--no-autostash",
            "--no-overwrite-ignore",
            "--",
            &checkout_head,
        ],
    )
    .await
    .map_err(|e| {
        e.with_context("fast-forward refused; source edits were not stashed or discarded")
    })?;
    Ok(())
}

/// Remove a registered linked checkout only after its committed work is merged.
///
/// Never removes the source, main repository, or process's current checkout.
/// Dirty, untracked, ignored, and unmerged file content is refused. Empty ignored
/// or untracked directories are scaffold removed by Git, without force. No
/// separate filesystem pruning or cleanup on failure occurs.
/// Assume-unchanged/skip-worktree index entries are refused without changing them.
/// Registration files are read through Unix descriptors or Windows pinned handles.
/// Cleanup requires Linux, macOS, or Windows descendant mount/link safeguards.
pub async fn remove(source: &Path, checkout: &Path) -> Result<(), WorktreeError> {
    crate::guarded::cleanup_supported()?;
    let (source, checkout) = registered(source, checkout).await?;
    let current = std::env::current_dir()
        .and_then(std::fs::canonicalize)
        .map_err(|e| {
            WorktreeError::NotStarted(format!(
                "cannot verify current directory before removal: {e}"
            ))
        })?;
    if current.starts_with(&checkout) {
        return Err(WorktreeError::NotStarted(
            "switch out of the current checkout before removing it".into(),
        ));
    }
    // Git status can omit nested .git files and special nodes. Inspect actual
    // entries against the bounded index, with no handles surviving an await.
    let tracked = crate::git::tracked_paths(&checkout).await?;
    let retained = crate::guarded::retained_content(&checkout, &tracked)?;
    if let Some(path) = retained {
        // A special node replacing a tracked file is an uncommitted change,
        // even if a no-index ignore query would match that tracked pathname.
        let ignored = if tracked.contains(&path) {
            false
        } else {
            crate::git::path_is_ignored(&checkout, &path).await?
        };
        return Err(WorktreeError::NotStarted(crate::status::retained_path(
            &path, ignored,
        )));
    }
    clean(&checkout, true).await?;
    let source_head = head(&source).await?;
    let checkout_head = head(&checkout).await?;
    ancestor(&source, &checkout_head, &source_head)
        .await
        .map_err(|e| {
            WorktreeError::NotStarted(format!(
                "checkout has commits not merged into source; merge them before removal: {e}"
            ))
        })?;
    let argument = crate::path::git_argument(&checkout)?;
    git_mutation(
        &source,
        &[
            OsStr::new("--work-tree=."),
            OsStr::new("worktree"),
            OsStr::new("remove"),
            OsStr::new("--"),
            argument.as_os_str(),
        ],
    )
    .await
    .map_err(|e| e.with_context("worktree removal refused; checkout was not force-removed"))?;
    Ok(())
}

pub(super) async fn repository_root(source: &Path) -> Result<PathBuf, WorktreeError> {
    let source = canonical(source)?;
    if !source.is_dir() {
        return Err(WorktreeError::NotStarted(
            "source working directory must be a directory".into(),
        ));
    }
    let mut fence = None;
    for ancestor in source.ancestors() {
        match std::fs::symlink_metadata(ancestor.join(".git")) {
            Ok(_) => {
                fence = Some(ancestor);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(WorktreeError::NotStarted(format!(
                    "cannot inspect selected repository boundary: {error}"
                )))
            }
        }
    }
    let fence = fence.ok_or_else(|| {
        WorktreeError::NotStarted("source has no enclosing .git repository boundary".into())
    })?;
    let root = canonical(&git_path(fence, &["rev-parse", "--show-toplevel"]).await?)?;
    if root != fence {
        return Err(WorktreeError::NotStarted("Git worktree differs from the selected repository root; remove the core.worktree redirect before retrying".into()));
    }
    Ok(root)
}

async fn registered(source: &Path, checkout: &Path) -> Result<(PathBuf, PathBuf), WorktreeError> {
    let source = repository_root(source).await?;
    let checkout = canonical(checkout)?;
    if source == checkout || source.starts_with(&checkout) {
        return Err(WorktreeError::NotStarted(
            "refusing the source/current repository; select a different linked checkout".into(),
        ));
    }
    // Inspect a bounded, actually opened regular .git file before invoking Git
    // in the candidate (main repositories and link/junction aliases are refused).
    let front = crate::guarded::read(&checkout, Path::new(".git"), 4096)
        .map_err(|e| e.with_context("checkout is not a safe linked worktree"))?;
    let common = resolve(&source, "--git-common-dir").await?;
    let checkout_root = canonical(
        &git_path(
            &checkout,
            &["--work-tree=.", "rev-parse", "--show-toplevel"],
        )
        .await?,
    )?;
    if checkout_root != checkout || resolve(&checkout, "--git-common-dir").await? != common {
        return Err(WorktreeError::NotStarted(
            "checkout is not a root in the selected source repository".into(),
        ));
    }
    let admin = resolve(&checkout, "--git-dir").await?;
    let registration = linked_layout(&checkout, &front)?;
    if registration.git_dir != admin || registration.common_dir != common {
        return Err(WorktreeError::NotStarted(
            "checkout registration changed or differs from the selected source repository".into(),
        ));
    }
    let entries = git_output(
        &source,
        &["--work-tree=.", "worktree", "list", "--porcelain", "-z"],
        false,
    )
    .await?;
    let mut found = false;
    for field in entries.split(|byte| *byte == 0) {
        if let Some(path) = field.strip_prefix(b"worktree ") {
            if canonical(&path_from_bytes(path)?).is_ok_and(|path| path == checkout) {
                found = true;
            }
        }
    }
    if !found {
        return Err(WorktreeError::NotStarted(
            "checkout is not registered with this repository; repair registration before retrying"
                .into(),
        ));
    }
    Ok((source, checkout))
}

/// Verified metadata coordinates for read-only inspection of a checkout.
#[derive(Debug)]
pub struct InspectionLayout {
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
}

impl InspectionLayout {
    /// The object store must be the direct, non-aliased repository directory.
    pub fn object_directory(&self) -> Result<PathBuf, WorktreeError> {
        let path = self.common_dir.join("objects");
        let resolved = canonical(&path)?;
        if resolved != path || !resolved.is_dir() {
            return Err(WorktreeError::NotStarted(
                "Git object directory differs from the verified repository location".into(),
            ));
        }
        Ok(resolved)
    }

    /// Snapshot the index through the same guarded file access as the checkout
    /// registration. A newly initialized checkout may have no index.
    pub fn read_index(&self) -> Result<Option<Vec<u8>>, WorktreeError> {
        let index = Path::new("index");
        match std::fs::symlink_metadata(self.git_dir.join(index)) {
            Ok(_) => crate::guarded::read(&self.git_dir, index, 64 * 1024 * 1024).map(Some),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(WorktreeError::NotStarted(format!(
                "cannot inspect Git index: {error}"
            ))),
        }
    }
}

/// Locate a repository's metadata without running Git or accepting a linked
/// checkout pointer without its registration backlink.
pub fn inspection_layout(checkout: &Path) -> Result<InspectionLayout, WorktreeError> {
    let checkout = canonical(checkout)?;
    let marker = checkout.join(".git");
    let metadata = std::fs::symlink_metadata(&marker).map_err(|error| {
        WorktreeError::NotStarted(format!("cannot inspect repository metadata: {error}"))
    })?;
    if metadata.is_dir() && canonical(&marker)? == marker {
        return Ok(InspectionLayout {
            git_dir: marker.clone(),
            common_dir: marker,
        });
    }
    let front = crate::guarded::read(&checkout, Path::new(".git"), 4096)?;
    linked_layout(&checkout, &front)
}

fn linked_layout(checkout: &Path, front: &[u8]) -> Result<InspectionLayout, WorktreeError> {
    let pointer = trim_line(front).strip_prefix(b"gitdir: ").ok_or_else(|| {
        WorktreeError::NotStarted("checkout .git file has no gitdir pointer".into())
    })?;
    let admin = canonical(&checkout.join(path_from_bytes(pointer)?))?;
    let worktrees = admin
        .parent()
        .filter(|parent| parent.file_name() == Some(OsStr::new("worktrees")))
        .ok_or_else(|| {
            WorktreeError::NotStarted("checkout has no linked-worktree administration entry".into())
        })?;
    let common = crate::guarded::read(&admin, Path::new("commondir"), 4096)?;
    let common = canonical(&admin.join(path_from_bytes(trim_line(&common))?))?;
    if worktrees.parent() != Some(common.as_path()) {
        return Err(WorktreeError::NotStarted(
            "worktree administration is not inside its recorded common repository".into(),
        ));
    }
    let backlink = crate::guarded::read(&admin, Path::new("gitdir"), 4096)?;
    let backlink = path_from_bytes(trim_line(&backlink))?;
    if canonical(&admin.join(backlink))? != canonical(&checkout.join(".git"))? {
        return Err(WorktreeError::NotStarted(
            "worktree registration backlink does not name the selected checkout".into(),
        ));
    }
    Ok(InspectionLayout {
        git_dir: admin,
        common_dir: common,
    })
}

async fn clean(root: &Path, ignored: bool) -> Result<(), WorktreeError> {
    if crate::git::hidden_index_entries(root).await? {
        return Err(WorktreeError::NotStarted(format!(
            "{} has assume-unchanged or skip-worktree index entries that can hide local edits; clear those flags and inspect changes before retrying",
            root.display()
        )));
    }
    let mut args = vec![
        "--work-tree=.",
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
        "--ignore-submodules=none",
    ];
    if ignored {
        // With -uall, traditional ignored reporting names retained files but
        // not empty directory scaffold. Git alone owns any eventual pruning.
        args.push("--ignored=traditional");
    }
    let output = git_output(root, &args, true).await?;
    crate::status::ensure_clean(&output)
        .map_err(|error| WorktreeError::NotStarted(format!("{}: {error}", root.display())))
}

async fn head(root: &Path) -> Result<String, WorktreeError> {
    let bytes = git_output(
        root,
        &["rev-parse", "--verify", "--end-of-options", "HEAD^{commit}"],
        false,
    )
    .await?;
    let head = std::str::from_utf8(trim_line(&bytes))
        .map_err(|_| WorktreeError::NotStarted("Git HEAD is not UTF-8".into()))?;
    if !matches!(head.len(), 40 | 64) || !head.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(WorktreeError::NotStarted(
            "Git returned an invalid commit id".into(),
        ));
    }
    Ok(head.to_owned())
}

async fn ancestor(root: &Path, older: &str, newer: &str) -> Result<(), WorktreeError> {
    git_output(root, &["merge-base", "--is-ancestor", older, newer], false).await?;
    Ok(())
}

async fn resolve(root: &Path, argument: &str) -> Result<PathBuf, WorktreeError> {
    canonical(&root.join(git_path(root, &["rev-parse", "--path-format=absolute", argument]).await?))
}

fn canonical(path: &Path) -> Result<PathBuf, WorktreeError> {
    std::fs::canonicalize(path)
        .map_err(|e| WorktreeError::NotStarted(format!("cannot resolve {}: {e}", path.display())))
}

fn trim_line(bytes: &[u8]) -> &[u8] {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    #[cfg(windows)]
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    bytes
}
