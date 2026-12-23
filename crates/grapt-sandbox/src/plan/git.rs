//! Git repository and worktree metadata discovery for sandbox protection.

use std::path::{Path, PathBuf};

use super::{canonical, SandboxConfigError};

/// Git control entries host Git reads as configuration, executable hooks or a
/// pointer to another repository's. Each is protected whether or not it exists,
/// so a sandboxed command cannot plant one for host Git to obey later.
/// `modules` and `worktrees` hold other repositories' controls, so each
/// namespace is protected whole, including entries created later.
const GIT_CONTROLS: [&str; 6] = [
    "config",
    "config.worktree",
    "hooks",
    "commondir",
    "modules",
    "worktrees",
];

/// The Git control paths a plan protects.
pub(super) struct GitControls {
    metadata_read_only: bool,
    pub(super) protected: Vec<PathBuf>,
    pub(super) files: Vec<(PathBuf, Vec<u8>)>,
}

impl GitControls {
    /// Protect one Git directory: the whole of it when metadata is
    /// read-only, else its controls.
    fn directory(&mut self, directory: &Path) {
        if self.metadata_read_only {
            self.protected.push(directory.to_path_buf());
            return;
        }
        self.protected
            .extend(GIT_CONTROLS.map(|name| directory.join(name)));
        // Git treats an empty worktree config as no settings and "." as
        // the Git directory itself when a commondir pointer is absent.
        self.files
            .push((directory.join("commondir"), b".\n".to_vec()));
        self.files
            .push((directory.join("config.worktree"), Vec::new()));
    }
}

/// Git control paths for the session's repository, the file slots
/// among them, and the repository root when the session starts below it.
pub(super) fn git_control_paths(
    root: &Path,
    metadata_read_only: bool,
) -> Result<(GitControls, Option<PathBuf>), SandboxConfigError> {
    let root = canonical(root)?;
    let mut dot_git = root.join(".git");
    let mut entry = None;
    // A session may start below the repository root. The nearest Git entry
    // owns its controls, including a linked worktree's common directory.
    for (depth, ancestor) in root.ancestors().enumerate() {
        if depth >= 64 {
            return Err(SandboxConfigError::RepositoryDepth);
        }
        let candidate = ancestor.join(".git");
        match std::fs::symlink_metadata(&candidate) {
            // Another command's hold on a missing name is no repository: the
            // one above it still owns these controls.
            Ok(metadata) if metadata.is_dir() && placeholder(&candidate)? => {}
            Ok(metadata) => {
                dot_git = candidate;
                entry = Some(metadata);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(SandboxConfigError::GitMetadata(error)),
        }
    }
    let mut controls = GitControls {
        metadata_read_only,
        protected: Vec::new(),
        files: Vec::new(),
    };
    let repo_root = dot_git
        .parent()
        .filter(|parent| *parent != root)
        .map(Path::to_path_buf);
    // Reserve session-local metadata unless .git is already a pointer file.
    // Nested sessions still cannot create a repository to shadow this one.
    if dot_git != root.join(".git") || !entry.as_ref().is_some_and(|metadata| metadata.is_file()) {
        let reserved = root.join(".git");
        controls.directory(&reserved);
    }
    let directory = match entry {
        Some(metadata) if metadata.is_symlink() => return Err(SandboxConfigError::SymlinkedGit),
        Some(metadata) if metadata.is_file() => {
            let text = bounded_git_path(&dot_git)?;
            let directory = text
                .strip_prefix("gitdir:")
                .ok_or(SandboxConfigError::GitPointerMalformed)?
                .trim();
            if metadata_read_only && directory.is_empty() {
                return Err(SandboxConfigError::GitPointerEmpty);
            }
            controls.protected.push(dot_git.clone());
            let repository = dot_git.parent().ok_or(SandboxConfigError::GitEntryParent)?;
            git_directory(&repository.join(directory), metadata_read_only)?
        }
        Some(metadata) if metadata.is_dir() => dot_git,
        Some(_) => return Err(SandboxConfigError::GitEntryKind),
        None => dot_git,
    };
    controls.directory(&directory);
    let common = directory.join("commondir");
    match std::fs::symlink_metadata(&common) {
        Ok(_) => {
            let path = git_directory(
                &directory.join(bounded_git_path(&common)?.trim()),
                metadata_read_only,
            )?;
            controls.directory(&path);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(SandboxConfigError::GitCommon(error)),
    }
    Ok((controls, repo_root))
}

/// Whether a running command only holds this missing name. A name that cannot
/// be told apart is an error, never a repository that hides the one above it.
fn placeholder(path: &Path) -> Result<bool, SandboxConfigError> {
    #[cfg(target_os = "linux")]
    {
        crate::Bwrap::target_entry(path)
            .map(|entry| entry != crate::TargetEntry::Present)
            .map_err(|error| SandboxConfigError::GitMetadata(std::io::Error::other(error)))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        Ok(false)
    }
}

fn git_directory(path: &Path, metadata_read_only: bool) -> Result<PathBuf, SandboxConfigError> {
    let path = canonical(path)?;
    if metadata_read_only {
        let metadata = std::fs::metadata(&path).map_err(SandboxConfigError::GitDirectory)?;
        if !metadata.is_dir() {
            return Err(SandboxConfigError::GitPointerNotDirectory);
        }
    }
    Ok(path)
}

fn bounded_git_path(path: &Path) -> Result<String, SandboxConfigError> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // A repository FIFO must not hold the planner open waiting for a writer.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, nix::libc::O_NONBLOCK);
    let file = options
        .open(path)
        .map_err(SandboxConfigError::GitPointerUnavailable)?;
    if !file
        .metadata()
        .map_err(SandboxConfigError::GitPointerUnavailable)?
        .is_file()
    {
        return Err(SandboxConfigError::GitPointerNotFile);
    }
    let mut text = String::new();
    file.take(4097)
        .read_to_string(&mut text)
        .map_err(SandboxConfigError::GitPointerUnavailable)?;
    if text.len() > 4096 || text.trim().is_empty() || text.trim().contains(['\n', '\r', '\0']) {
        return Err(SandboxConfigError::GitPointerBound);
    }
    Ok(text)
}
