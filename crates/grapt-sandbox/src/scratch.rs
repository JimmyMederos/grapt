//! Per-command private scratch temp directory for Linux and Windows sandboxes
//! when the shared host temp directory is an ancestor of the workspace.

use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;

#[cfg(unix)]
pub(crate) fn unix_scratch_anchor_path(parent: &Path) -> PathBuf {
    parent.join(format!("grapt-scratch-{}", nix::unistd::geteuid().as_raw()))
}

#[cfg(any(target_os = "linux", all(unix, test)))]
mod unix;
#[cfg(any(target_os = "linux", all(unix, test)))]
pub(crate) use unix::ensure_unix_scratch_anchor;
#[cfg(any(target_os = "linux", all(unix, test)))]
use unix::PinnedScratch;

/// Failure returned by the caller-supplied scratch entropy source.
#[cfg(any(target_os = "linux", all(unix, test)))]
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ScratchEntropyError(Box<dyn std::error::Error + Send + Sync>);

#[cfg(any(target_os = "linux", all(unix, test)))]
impl ScratchEntropyError {
    pub fn new(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self(Box::new(error))
    }
}

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::PinnedScratch;

#[cfg(not(any(unix, windows)))]
struct PinnedScratch {
    path: std::path::PathBuf,
}

#[cfg(not(any(unix, windows)))]
impl PinnedScratch {
    fn create(parent: &Path) -> Result<Self, ScratchError> {
        let path = tempfile::Builder::new()
            .prefix("grapt-sandbox-tmp-")
            .tempdir_in(parent)
            .map_err(ScratchError::Unavailable)?
            .keep();
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn cleanup(self) -> Result<(), ScratchError> {
        std::fs::remove_dir(&self.path).map_err(ScratchError::RootRemoval)
    }

    fn verify_canonical_path(&self, _canonical: &Path) -> Result<(), ScratchError> {
        Ok(())
    }
}

/// Why private scratch could not be prepared, verified, or released.
#[cfg(any(target_os = "linux", windows, test))]
#[derive(Debug, thiserror::Error)]
pub(crate) enum ScratchError {
    #[error("sandbox private temp directory unavailable: {0}")]
    Unavailable(#[source] std::io::Error),
    #[error("sandbox private temp directory is not Unicode")]
    NotUnicode,
    #[error("sandbox private temp cleanup skipped because child termination was not confirmed")]
    CleanupSkipped,
    #[error("{0}")]
    Compound(#[source] Compound),
    #[cfg(not(any(unix, windows)))]
    #[error("sandbox private temp root rmdir failed: {0}")]
    RootRemoval(#[source] std::io::Error),
    #[cfg(unix)]
    #[error("{0}")]
    Platform(#[from] unix::UnixScratchError),
    #[cfg(windows)]
    #[error("{0}")]
    Platform(#[from] windows::WindowsScratchError),
}

/// One retained failure, whatever layer produced it.
#[cfg(any(target_os = "linux", windows, test))]
pub(crate) type Cause = Box<dyn std::error::Error + Send + Sync>;

/// A primary failure followed by the secondary failures it left behind,
/// rendered as `primary; secondary; ...`.
#[cfg(any(target_os = "linux", windows, test))]
#[derive(Debug)]
pub(crate) struct Compound {
    primary: Cause,
    secondary: Vec<Cause>,
}

#[cfg(any(target_os = "linux", windows, test))]
impl std::fmt::Display for Compound {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.primary.fmt(formatter)?;
        for extra in &self.secondary {
            write!(formatter, "; {extra}")?;
        }
        Ok(())
    }
}

#[cfg(any(target_os = "linux", windows, test))]
impl std::error::Error for Compound {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.primary.as_ref())
    }
}

/// Owned private scratch temp directory attached to one sandboxed child.
///
/// `TempDir`'s recursive drop fallback is disarmed immediately at allocation;
/// an OS directory handle is pinned at creation and held until explicit
/// confined cleanup after child termination is confirmed.
#[cfg(any(target_os = "linux", windows, test))]
pub(crate) struct PrivateScratch {
    pinned: Option<PinnedScratch>,
}

#[cfg(any(target_os = "linux", windows, test))]
impl PrivateScratch {
    pub(crate) fn attach(
        private_temp_parent: Option<&Path>,
        #[cfg(unix)] profile_scope: &str,
        #[cfg(unix)] next_suffix: &mut dyn FnMut() -> Result<String, ScratchEntropyError>,
        policy: &mut crate::Policy,
        environment: &mut Vec<String>,
    ) -> Result<Option<Self>, ScratchError> {
        let Some(parent) = private_temp_parent else {
            return Ok(None);
        };
        #[cfg(unix)]
        let pinned = PinnedScratch::create(parent, profile_scope, next_suffix)?;
        #[cfg(not(unix))]
        let pinned = PinnedScratch::create(parent)?;
        let canonical_private = match std::fs::canonicalize(pinned.path()) {
            Ok(path) => path,
            Err(error) => {
                let cleanup_err = pinned.cleanup().err().map(ScratchError::from);
                return Err(compound(ScratchError::Unavailable(error), cleanup_err));
            }
        };
        if let Err(reason) = pinned.verify_canonical_path(&canonical_private) {
            let cleanup_err = pinned.cleanup().err().map(ScratchError::from);
            return Err(compound(reason.into(), cleanup_err));
        }
        let Some(text) = canonical_private.to_str() else {
            let cleanup_err = pinned.cleanup().err().map(ScratchError::from);
            return Err(compound(ScratchError::NotUnicode, cleanup_err));
        };
        environment.retain(|entry| {
            !entry.split_once('=').is_some_and(|(name, _)| {
                name.eq_ignore_ascii_case("TMPDIR")
                    || name.eq_ignore_ascii_case("TEMP")
                    || name.eq_ignore_ascii_case("TMP")
            })
        });
        environment.push(format!("TMPDIR={text}"));
        environment.push(format!("TEMP={text}"));
        environment.push(format!("TMP={text}"));
        policy.writable_roots.push(canonical_private);
        Ok(Some(Self {
            pinned: Some(pinned),
        }))
    }

    #[cfg(test)]
    pub(super) fn path(&self) -> Option<&Path> {
        self.pinned.as_ref().map(PinnedScratch::path)
    }

    pub(crate) fn cleanup(mut self) -> Result<(), ScratchError> {
        let Some(pinned) = self.pinned.take() else {
            return Ok(());
        };
        pinned.cleanup().map_err(ScratchError::from)
    }

    /// Release the pinned handles without walking or removing scratch when
    /// child termination could not be confirmed.
    pub(crate) fn abandon_unreaped(mut self) {
        let _ = self.pinned.take();
    }
}

/// Run confined scratch cleanup only when the child is confirmed stopped;
/// otherwise release handles without walking scratch and return an explicit
/// error so callers preserve it alongside the primary failure.
#[cfg(any(target_os = "linux", windows, test))]
pub(crate) fn cleanup_after_stop(
    scratch: Option<PrivateScratch>,
    child_stopped: bool,
) -> Option<ScratchError> {
    let scratch = scratch?;
    if child_stopped {
        scratch.cleanup().err()
    } else {
        scratch.abandon_unreaped();
        Some(ScratchError::CleanupSkipped)
    }
}

/// Finalize a completed child's exit code alongside scratch cleanup without
/// overwriting a child's nonzero exit code with generic status 1.
#[cfg(any(target_os = "linux", windows, test))]
pub(crate) fn finish_with_exit_code(
    code: i32,
    cleanup: Result<(), ScratchError>,
) -> (i32, Option<ScratchError>) {
    match cleanup {
        Ok(()) => (code, None),
        Err(error) if code == 0 => (1, Some(error)),
        Err(error) => (code, Some(error)),
    }
}

/// Preserve secondary kill/reap/receipt/cleanup errors alongside the primary
/// launch or observation error instead of discarding them.
#[cfg(any(target_os = "linux", windows, test))]
pub(crate) fn combine_errors<const N: usize>(
    primary: impl Into<Cause>,
    extras: [Option<Cause>; N],
) -> Compound {
    Compound {
        primary: primary.into(),
        secondary: extras
            .into_iter()
            .flatten()
            .filter(|extra| !extra.to_string().is_empty())
            .collect(),
    }
}

/// A scratch failure, with the cleanup failure it left behind if any.
#[cfg(any(target_os = "linux", windows, test))]
fn compound(primary: ScratchError, cleanup: Option<ScratchError>) -> ScratchError {
    match cleanup {
        None => primary,
        Some(cleanup) => ScratchError::Compound(combine_errors(primary, [Some(cleanup.into())])),
    }
}

#[cfg(test)]
mod tests;
