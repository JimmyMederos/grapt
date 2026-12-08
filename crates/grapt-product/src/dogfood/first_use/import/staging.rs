//! A claimed staging directory under kernel exclusion. A retry can recover
//! the one unpublished generation left by process death.
use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};

use grapt_service::installation::TemporaryPrefixGuard;

// Keep the initializer allowance plus state, owner, lock and listing per account.
const STAGED_FILE_CAP: usize = 32 + 4 * grapt_connections::store::CONNECTION_CAP;

use grapt_service::installation::PrefixError;

#[derive(Debug, thiserror::Error)]
pub(super) enum StageError {
    #[error("profile needs a parent directory")]
    MissingParent,
    #[error("profile needs a final directory name")]
    MissingName,
    #[error("profile parent cannot be resolved")]
    Parent(#[source] std::io::Error),
    #[error("profile is being initialized; wait for setup to finish, then retry")]
    Busy(#[source] PrefixError),
    #[error("profile initialization exclusion refused: {0}")]
    Exclusion(#[source] PrefixError),
    #[error("profile publication refused: {:?}; preserve {} and rerun setup with an unused profile directory", .source.kind(), .target.display())]
    Publish {
        target: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("profile staging context cleanup refused: {0}")]
    ContextCleanup(#[source] PrefixError),
    #[error("profile {} is already published; use it", .0.display())]
    AlreadyPublished(PathBuf),
    #[error("profile {} already exists; choose an unused profile directory; if setup was interrupted, move it aside, then rerun setup", .0.display())]
    AlreadyExists(PathBuf),
    #[error("profile {} is unreadable: {:?}; repair access before setup", .path.display(), .source.kind())]
    TargetUnreadable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("initialization directory is unreadable")]
    DirectoryUnreadable(#[source] std::io::Error),
    #[error("initialization directory must be a real private directory")]
    NotPrivateDirectory,
    #[error("initialization directory cannot be created: {:?}", .0.kind())]
    CreateDirectory(#[source] std::io::Error),
    #[error("profile directory protection failed: {}", grapt_login::profile_security::failure_diagnostic(.0))]
    ProtectDirectory(#[source] std::io::Error),
    #[error("{protection}. Could not remove the empty staging directory ({:?})", .cleanup.kind())]
    ProtectCleanup {
        #[source]
        protection: Box<StageError>,
        cleanup: std::io::Error,
    },
    #[error("unfinished initialization must be a real staging directory; preserve it")]
    UnsafeStagingDirectory,
    #[error("unfinished initialization is unreadable: {:?}", .0.kind())]
    StagingUnreadable(#[source] std::io::Error),
    #[error("unfinished initialization cannot be listed")]
    List(#[source] std::io::Error),
    #[error("unfinished initialization entry is unreadable")]
    Entry(#[source] std::io::Error),
    #[error("unfinished initialization file is unreadable")]
    File(#[source] std::io::Error),
    #[error("unfinished initialization exceeds its flat {STAGED_FILE_CAP}-file bound or contains an unsupported entry; preserve it")]
    UnsafeStagedContents,
    #[error("unfinished initialization file cannot be removed; preserve it")]
    RemoveFile(#[source] std::io::Error),
    #[error("unfinished initialization directory cannot be removed")]
    RemoveDirectory(#[source] std::io::Error),
    #[cfg(test)]
    #[error("{0}")]
    CrashFixture(String),
}

#[derive(Debug, thiserror::Error)]
pub(super) enum InitializeStageError<E> {
    #[error("{0}")]
    Stage(#[from] StageError),
    #[error("{0}")]
    Provision(#[source] E),
    #[error("Published profile {}. {cleanup}", .published.display())]
    Published {
        published: PathBuf,
        #[source]
        cleanup: StageError,
    },
    #[error("{error}. {cleanup}")]
    FailedWithCleanup {
        #[source]
        error: Box<Self>,
        cleanup: StageError,
    },
}

impl From<InitializeStageError<Self>> for String {
    fn from(error: InitializeStageError<Self>) -> Self {
        error.to_string()
    }
}

struct StagedProfile {
    exclusion: TemporaryPrefixGuard,
    root: PathBuf,
    target: PathBuf,
}

impl StagedProfile {
    fn begin(requested: &Path) -> Result<Self, StageError> {
        let parent = requested.parent().ok_or(StageError::MissingParent)?;
        let name = requested.file_name().ok_or(StageError::MissingName)?;
        let parent = fs::canonicalize(parent).map_err(StageError::Parent)?;
        let target = parent.join(name);
        let digest = ring::digest::digest(&ring::digest::SHA256, name.as_encoded_bytes());
        let key: String = digest
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let context = parent.join(format!(".grapt-init-{key}"));
        private_directory(&context, true)?;
        let exclusion = TemporaryPrefixGuard::exclusive(&context).map_err(|error| match error {
            PrefixError::Busy => StageError::Busy(error),
            PrefixError::Nonregular
            | PrefixError::Changed
            | PrefixError::Writable
            | PrefixError::Io(_)
            | PrefixError::StartBound => StageError::Exclusion(error),
        })?;
        let root = context.join("profile");
        Ok(Self {
            exclusion,
            root,
            target,
        })
    }

    fn publish(&self) -> Result<PathBuf, StageError> {
        let (root, target) = (&self.root, &self.target);
        #[cfg(test)]
        super::tests::fresh_crash::cut(target, "publish").map_err(StageError::CrashFixture)?;
        absent_or_published(target)?;
        // Unix rename can replace only an EMPTY destination directory. The exclusion
        // stays held through publish, so another initializer cannot race.
        fs::rename(root, target).map_err(|source| StageError::Publish {
            target: target.clone(),
            source,
        })?;
        #[cfg(test)]
        super::tests::fresh_crash::cut(target, "receipt").map_err(StageError::CrashFixture)?;
        Ok(target.clone())
    }

    fn finish(self) -> Result<(), StageError> {
        clean_claimed(&self.root)?;
        self.remove_context()
    }

    fn remove_context(self) -> Result<(), StageError> {
        self.exclusion
            .remove_empty_context()
            .map_err(StageError::ContextCleanup)
    }
}

pub(super) fn initialize<E>(
    requested: &Path,
    provision: impl FnOnce(&Path) -> Result<(), E>,
) -> Result<PathBuf, InitializeStageError<E>> {
    let staged = StagedProfile::begin(requested)?;
    if let Err(error) = absent_or_published(&staged.target) {
        // A refused destination never claims an earlier generation. Only
        // retire the lock context if there is no staged profile inside it.
        if fs::symlink_metadata(&staged.root)
            .is_err_and(|failure| failure.kind() == std::io::ErrorKind::NotFound)
        {
            return with_cleanup(Err(error.into()), staged.remove_context());
        }
        return Err(error.into());
    }
    clean_claimed(&staged.root)?;
    let result = private_directory(&staged.root, false)
        .map_err(InitializeStageError::Stage)
        .and_then(|()| provision(&staged.root).map_err(InitializeStageError::Provision))
        .and_then(|()| staged.publish().map_err(InitializeStageError::Stage));
    with_cleanup(result, staged.finish())
}

fn with_cleanup<E>(
    result: Result<PathBuf, InitializeStageError<E>>,
    cleanup: Result<(), StageError>,
) -> Result<PathBuf, InitializeStageError<E>> {
    match (result, cleanup) {
        (result, Ok(())) => result,
        (Ok(published), Err(cleanup)) => {
            Err(InitializeStageError::Published { published, cleanup })
        }
        (Err(error), Err(cleanup)) => Err(InitializeStageError::FailedWithCleanup {
            error: Box::new(error),
            cleanup,
        }),
    }
}

fn absent_or_published(path: &Path) -> Result<(), StageError> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(_) if published_own_profile(path) => {
            Err(StageError::AlreadyPublished(path.to_path_buf()))
        }
        Ok(_) => Err(StageError::AlreadyExists(path.to_path_buf())),
        Err(source) => Err(StageError::TargetUnreadable {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// This install's own complete published profile: a configuration stamped by
/// this build over a store that is openable (or mid-replay). The
/// configuration is parsed with the account's own JSONC decoder: a published
/// profile keeps its source document's comments. The check is conservative
/// and read-only; anything it cannot verify keeps the generic refusal above.
fn published_own_profile(path: &Path) -> bool {
    // Bounded regular-file read: a non-file or oversized configuration is
    // conservatively "not published", and the read never blocks or
    // over-acquires.
    let spelling = crate::dogfood::legacy_names::config_resolution(path).spelling;
    let Ok(config_bytes) = crate::dogfood::first_use::read_bounded_regular_file(
        &path.join(spelling.config_jsonc()),
        "the published profile configuration",
        64 * 1_024,
    ) else {
        return false;
    };
    let Ok(parsed) = super::decode(&config_bytes) else {
        return false;
    };
    let Ok(own_build) = crate::dogfood::first_use::executable_build() else {
        return false;
    };
    let stamped = parsed
        .value()
        .get("product")
        .and_then(|product| product.value().get("build"))
        .and_then(|value| value.value().as_str())
        .is_some_and(|build| build == own_build);
    if !stamped {
        return false;
    }
    // Discovery only: this asks whether the profile can be opened at all, and
    // it runs while a user waits, so it must not walk every page.
    matches!(
        grapt_store::preflight_metadata_read_only(&path.join("database.sqlite3")),
        grapt_store::StoreReadiness::Ready | grapt_store::StoreReadiness::HotJournal
    )
}

fn linked(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_type().is_symlink() || metadata.file_attributes() & 0x0000_0400 != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

fn private_directory(path: &Path, existing: bool) -> Result<(), StageError> {
    #[cfg(unix)]
    let mut directory = fs::DirBuilder::new();
    #[cfg(not(unix))]
    let directory = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut directory, 0o700);
    match directory.create(path) {
        Ok(()) => protect(path).map_err(|error| match fs::remove_dir(path) {
            Ok(()) => error,
            Err(cleanup) => StageError::ProtectCleanup {
                protection: Box::new(error),
                cleanup,
            },
        }),
        Err(error) if existing && error.kind() == std::io::ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(path).map_err(StageError::DirectoryUnreadable)?;
            if !metadata.is_dir() || linked(&metadata) {
                return Err(StageError::NotPrivateDirectory);
            }
            protect(path)
        }
        Err(error) => Err(StageError::CreateDirectory(error)),
    }
}

fn protect(path: &Path) -> Result<(), StageError> {
    grapt_login::profile_security::protect_directory(path).map_err(StageError::ProtectDirectory)
}

/// Only the exact reserved generation while its kernel exclusion is held.
/// Validate the complete bounded set before removing anything. No recursive
/// traversal, source-directory cleanup or existing-profile deletion occurs.
fn clean_claimed(root: &Path) -> Result<(), StageError> {
    match fs::symlink_metadata(root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Ok(metadata) if metadata.is_dir() && !linked(&metadata) => {}
        Ok(_) => return Err(StageError::UnsafeStagingDirectory),
        Err(error) => return Err(StageError::StagingUnreadable(error)),
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(root)
        .map_err(StageError::List)?
        .take(STAGED_FILE_CAP + 1)
    {
        let entry = entry.map_err(StageError::Entry)?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(StageError::File)?;
        if files.len() == STAGED_FILE_CAP || !metadata.is_file() || linked(&metadata) {
            return Err(StageError::UnsafeStagedContents);
        }
        files.push(path);
    }
    for path in files {
        fs::remove_file(path).map_err(StageError::RemoveFile)?;
    }
    fs::remove_dir(root).map_err(StageError::RemoveDirectory)
}

#[cfg(test)]
mod tests;
