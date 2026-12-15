//! Independent read-only Git observation; capture and restore never run Git.
use super::{RepositoryRootError, RepositoryRootFinder};
use crate::checkpoint::{VcsObserver, WorkspaceObservation};
use grapt_types::{
    BranchName, BranchState, GitCommitId, PathIdentity, VcsBaseline, VcsUnavailableReason,
    WorktreeIdentity,
};
use std::io::Read;
use std::path::{Path, PathBuf};

pub struct Observer {
    root: PathBuf,
    find_repository_root: RepositoryRootFinder,
}

impl core::fmt::Debug for Observer {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("Observer")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl Observer {
    pub fn new(root: PathBuf, find_repository_root: RepositoryRootFinder) -> Self {
        Self {
            root,
            find_repository_root,
        }
    }
}

#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    any(
        target_arch = "x86_64",
        target_arch = "x86",
        target_arch = "riscv64",
        target_arch = "riscv32",
        target_arch = "s390x",
        target_arch = "loongarch64"
    )
))]
const UNIX_O_NONBLOCK: i32 = 0o4000;
#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    any(
        target_arch = "x86_64",
        target_arch = "x86",
        target_arch = "riscv64",
        target_arch = "riscv32",
        target_arch = "s390x",
        target_arch = "loongarch64"
    )
))]
const UNIX_O_NOFOLLOW: i32 = 0o400000;

#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "powerpc",
        target_arch = "powerpc64"
    )
))]
const UNIX_O_NONBLOCK: i32 = 0o4000;
#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "powerpc",
        target_arch = "powerpc64"
    )
))]
const UNIX_O_NOFOLLOW: i32 = 0o100000;

#[cfg(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
const UNIX_O_NONBLOCK: i32 = 0x0004;
#[cfg(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
const UNIX_O_NOFOLLOW: i32 = 0x0100;

fn text(path: &Path, bound: u64) -> Result<Option<String>, ObserveError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !super::manifest::linked(&metadata) => {}
        Ok(_) => return Err(ObserveError::MetadataNotRegularUnlinked),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(ObserveError::Io(error)),
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(UNIX_O_NOFOLLOW | UNIX_O_NONBLOCK);
    }
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(&mut options, 0x0020_0000);
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(ObserveError::Io(error)),
    };
    let opened = file.metadata()?;
    if !opened.is_file() || super::manifest::linked(&opened) {
        return Err(ObserveError::OpenedMetadataNotRegularUnlinked);
    }
    if opened.len() > bound {
        return Err(ObserveError::MetadataBound);
    }
    let mut bytes = Vec::new();
    file.take(bound + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > bound {
        return Err(ObserveError::MetadataGrewBeyondBound);
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(ObserveError::Utf8)
}

fn identity(path: &Path) -> Result<PathIdentity, ObserveError> {
    let path = std::fs::canonicalize(path)?;
    let value = path
        .to_str()
        .filter(|value| value.len() <= 4096)
        .ok_or(ObserveError::MetadataPathInvalid)?;
    Ok(PathIdentity::canonical(value))
}

fn unavailable() -> VcsBaseline {
    VcsBaseline::Unavailable {
        reason: VcsUnavailableReason::MetadataUnreadable,
    }
}

impl Observer {
    fn inspect(&self) -> Result<(WorktreeIdentity, VcsBaseline), ObserveError> {
        let root = identity(&self.root)?;
        let Some(ancestor) =
            (self.find_repository_root)(&self.root, 64).map_err(ObserveError::RepositoryRoot)?
        else {
            return Ok((WorktreeIdentity::Plain { root }, VcsBaseline::NotVersioned));
        };
        let candidate = ancestor.join(".git");
        let git = match std::fs::symlink_metadata(&candidate) {
            Ok(metadata) if super::manifest::linked(&metadata) => {
                return Err(ObserveError::LinkedGitEntry);
            }
            Ok(metadata) if metadata.is_dir() => candidate,
            Ok(metadata) if metadata.is_file() => {
                let pointer = text(&candidate, 4096)?.ok_or(ObserveError::PointerDisappeared)?;
                let directory = pointer
                    .trim()
                    .strip_prefix("gitdir: ")
                    .ok_or(ObserveError::PointerMalformed)?;
                std::fs::canonicalize(ancestor.join(directory))?
            }
            Ok(_) => return Err(ObserveError::GitEntryUnsupportedKind),
            Err(error) => return Err(ObserveError::Io(error)),
        };
        let common = match text(&git.join("commondir"), 4096)? {
            Some(pointer) => std::fs::canonicalize(git.join(pointer.trim()))?,
            None => git.clone(),
        };
        let worktree = WorktreeIdentity::Git {
            root,
            common_dir: identity(&common)?,
            git_dir: identity(&git)?,
        };
        let head = text(&git.join("HEAD"), 4096)?.ok_or(ObserveError::HeadMissing)?;
        let head = head.trim();
        let Some(reference) = head.strip_prefix("ref: ") else {
            return Ok((
                worktree,
                VcsBaseline::Git {
                    head: GitCommitId::new(head).ok_or(ObserveError::DetachedHeadMalformed)?,
                    branch: BranchState::Detached,
                },
            ));
        };
        let branch_text = reference
            .strip_prefix("refs/heads/")
            .ok_or(ObserveError::HeadOutsideBranches)?;
        if Path::new(branch_text)
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
        {
            return Err(ObserveError::BranchReferenceEscapes);
        }
        let branch = BranchName::new(branch_text).ok_or(ObserveError::BranchNameMalformed)?;
        let commit = match text(&common.join(reference), 4096)? {
            Some(commit) => Some(commit.trim().to_owned()),
            None => {
                let mut matched = None;
                if let Some(packed) = text(&common.join("packed-refs"), 4 * 1024 * 1024)? {
                    for line in packed.lines() {
                        if line.starts_with(['#', '^']) || line.is_empty() {
                            continue;
                        }
                        let (commit, name) = line
                            .split_once(' ')
                            .ok_or(ObserveError::PackedReferenceMalformed)?;
                        if name == reference {
                            if matched.is_some() {
                                return Err(ObserveError::PackedReferenceDuplicated);
                            }
                            matched = Some(commit.to_owned());
                        }
                    }
                }
                matched
            }
        };
        let baseline = match commit {
            Some(commit) => VcsBaseline::Git {
                head: GitCommitId::new(commit).ok_or(ObserveError::CommitMalformed)?,
                branch: BranchState::Symbolic(branch),
            },
            None => VcsBaseline::GitUnborn { branch },
        };
        Ok((worktree, baseline))
    }
}

impl VcsObserver for Observer {
    fn observe(&mut self, _root: &PathIdentity) -> WorkspaceObservation {
        match self.inspect() {
            Ok((worktree, baseline)) => WorkspaceObservation::new(worktree, baseline),
            Err(_) => WorkspaceObservation::new(
                WorktreeIdentity::Plain {
                    root: PathIdentity::canonical(self.root.to_string_lossy()),
                },
                unavailable(),
            ),
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum ObserveError {
    #[error("Git metadata must be a regular, unlinked file")]
    MetadataNotRegularUnlinked,
    #[error("opened Git metadata is not a regular, unlinked file")]
    OpenedMetadataNotRegularUnlinked,
    #[error("Git metadata exceeds its read bound")]
    MetadataBound,
    #[error("Git metadata grew beyond its read bound")]
    MetadataGrewBeyondBound,
    #[error("Git metadata path is invalid")]
    MetadataPathInvalid,
    #[error("Git metadata is linked")]
    LinkedGitEntry,
    #[error("Git metadata has an unsupported kind")]
    GitEntryUnsupportedKind,
    #[error("Git pointer disappeared")]
    PointerDisappeared,
    #[error("Git pointer is malformed")]
    PointerMalformed,
    #[error("Git HEAD is absent")]
    HeadMissing,
    #[error("Git HEAD is malformed")]
    DetachedHeadMalformed,
    #[error("Git HEAD is not a branch")]
    HeadOutsideBranches,
    #[error("Git branch reference escapes its namespace")]
    BranchReferenceEscapes,
    #[error("Git branch name is malformed")]
    BranchNameMalformed,
    #[error("packed Git reference is malformed")]
    PackedReferenceMalformed,
    #[error("packed Git reference is duplicated")]
    PackedReferenceDuplicated,
    #[error("Git commit is malformed")]
    CommitMalformed,
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Utf8(#[source] std::string::FromUtf8Error),
    #[error("{0}")]
    RepositoryRoot(#[source] RepositoryRootError),
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_observation_refuses_a_fifo_without_waiting_for_input(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::fs::OpenOptions;
        use std::os::unix::fs::OpenOptionsExt;

        let root = tempfile::tempdir()?;
        let head = root.path().join("HEAD");
        let status = std::process::Command::new("mkfifo")
            .arg("-m")
            .arg("600")
            .arg(&head)
            .status()?;
        assert!(status.success(), "mkfifo failed: {status}");
        // Keep the pipe open with no available bytes. Dropping this handle also
        // releases the reader if the production code accidentally attempts a read.
        let held = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(UNIX_O_NONBLOCK)
            .open(&head)?;
        let (send, received) = std::sync::mpsc::sync_channel(1);
        let observer = std::thread::spawn(move || {
            let _ = send.send(text(&head, 4096));
        });
        let observed = received.recv_timeout(std::time::Duration::from_secs(2));
        drop(held);
        observer
            .join()
            .map_err(|_| "Git metadata observer panicked")?;
        assert!(matches!(observed?, Err(error) if error.to_string().contains("regular")));
        Ok(())
    }
}
