//! Independent read-only Git observation; capture and restore never run Git.
use crate::checkpoint::{VcsObserver, WorkspaceObservation};
use grapt_types::{
    BranchName, BranchState, GitCommitId, PathIdentity, VcsBaseline, VcsUnavailableReason,
    WorktreeIdentity,
};
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub(super) struct Observer {
    pub root: PathBuf,
}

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
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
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
        let Some(ancestor) = crate::dogfood::locations::repository_root_with_limit(&self.root, 64)
            .map_err(ObserveError::RepositoryRoot)?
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
    RepositoryRoot(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn checkpoint_observation_refuses_a_fifo_without_waiting_for_input(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::fs::OpenOptions;
        use std::os::unix::fs::OpenOptionsExt;

        let root = tempfile::tempdir()?;
        let head = root.path().join("HEAD");
        nix::unistd::mkfifo(
            &head,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )?;
        // Keep the pipe open with no available bytes. Dropping this handle also
        // releases the reader if the production code accidentally attempts a read.
        let held = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(nix::libc::O_NONBLOCK)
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

    #[test]
    fn checkpoint_observer_respects_the_repository_ceiling() -> Result<(), std::io::Error> {
        let root =
            std::env::temp_dir().join(format!("grapt-checkpoint-ceiling-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        for directory in [root.clone(), root.join("plain/nested")] {
            std::fs::create_dir_all(directory.join(".git"))?;
            std::fs::write(directory.join(".git/HEAD"), "ref: refs/heads/main\n")?;
        }
        std::fs::create_dir_all(root.join("broken/.git"))?;
        let result = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "dogfood::tools::coding::checkpoints::observer::tests::ceiling_child",
                "--ignored",
                "--nocapture",
            ])
            .env("GRAPT_CHECKPOINT_CEILING_FIXTURE", &root)
            .env("GIT_CEILING_DIRECTORIES", &root)
            .status();
        let cleanup = std::fs::remove_dir_all(&root);
        let status = result?;
        cleanup?;
        assert!(
            status.success(),
            "checkpoint ceiling child failed: {status}"
        );
        Ok(())
    }

    #[test]
    #[ignore = "isolated child of checkpoint_observer_respects_the_repository_ceiling"]
    fn ceiling_child() -> Result<(), Box<dyn std::error::Error>> {
        let root = PathBuf::from(
            std::env::var_os("GRAPT_CHECKPOINT_CEILING_FIXTURE")
                .ok_or("missing ceiling fixture")?,
        );
        let (worktree, baseline) = Observer {
            root: root.join("plain"),
        }
        .inspect()?;
        assert!(matches!(worktree, WorktreeIdentity::Plain { .. }));
        assert_eq!(baseline, VcsBaseline::NotVersioned);
        assert!(Observer {
            root: root.join("broken")
        }
        .inspect()
        .is_err());
        for directory in [root.clone(), root.join("plain/nested")] {
            let (worktree, baseline) = Observer { root: directory }.inspect()?;
            assert!(matches!(worktree, WorktreeIdentity::Git { .. }));
            assert!(matches!(baseline, VcsBaseline::GitUnborn { .. }));
        }
        Ok(())
    }
}
