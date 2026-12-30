//! Contained shell creation without owning terminal I/O or effect authorization.
//!
//! The caller supplies an already resolved policy and a native command line,
//! owns the inherited console and supervises the process tree. An unavailable
//! backend returns a degraded refusal; this crate never launches a fallback.
use grapt_types::RealizedEnforcement;
use std::path::PathBuf;

/// The most paths one sandbox policy names across its readable, writable,
/// protected and denied lists, and the most write targets or file
/// placeholders it carries. Refusals name this bound as 256.
pub const MAX_POLICY_PATHS: usize = 256;
const _: () = assert!(MAX_POLICY_PATHS == 256, "refusal texts name 256 paths");

mod error {
    //! Typed preparation failures for the contained-launch backends.

    use std::fmt;

    /// A failure raised while preparing a contained shell, before the backend
    /// returns a running process. Each variant carries the backend's exact
    /// diagnostic; the launch boundary folds it into a `SpawnFailure` refusal
    /// with `effects_possible` decided where the attempt is known.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum SandboxError {
        /// Request, policy, write-target or path validation refused the input.
        Invalid(String),
        /// Backend preparation failed: mounts, profiles, filters, registries,
        /// leases, or launcher startup.
        Preparation(String),
        /// The backend's inner helper failed after containment was installed.
        Helper(String),
    }

    impl SandboxError {
        /// The exact user-facing diagnostic, preserved from the original string.
        pub fn message(&self) -> &str {
            match self {
                Self::Invalid(message) | Self::Preparation(message) | Self::Helper(message) => {
                    message
                }
            }
        }
    }

    impl fmt::Display for SandboxError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str(self.message())
        }
    }

    impl std::error::Error for SandboxError {}
}
pub use error::SandboxError;

mod policy {
    //! Sandbox network and filesystem policy vocabulary.

    use std::path::PathBuf;

    /// Network policy for the contained process and its descendants.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum NetworkAccess {
        Off,
        On,
    }

    /// Native filesystem paths, resolved by the effect owner before spawning.
    /// Protected paths remain readable but cannot be written, even beneath a
    /// writable root; denied paths cannot be read either. Missing protected paths
    /// are valid so creating a new config file cannot evade the restriction.
    #[derive(Debug, Clone)]
    pub struct Policy {
        pub readable_roots: Vec<PathBuf>,
        pub writable_roots: Vec<PathBuf>,
        pub protected_paths: Vec<PathBuf>,
        pub denied_paths: Vec<PathBuf>,
        pub network: NetworkAccess,
        /// Protected or denied files another program reads whenever they exist,
        /// so a missing one cannot be held by an empty placeholder directory.
        pub file_placeholders: Vec<FilePlaceholder>,
    }

    /// A protected or denied path that names a file. While a contained command
    /// runs, a missing one is held by a read-only file of `contents` rather than
    /// an empty directory, so programs that read it whenever it exists keep
    /// working. A denied one whose directory is missing is not held at all. Each
    /// placeholder's path must also be a protected or denied path.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct FilePlaceholder {
        pub path: PathBuf,
        pub contents: Vec<u8>,
    }
}
pub use policy::{FilePlaceholder, NetworkAccess, Policy};

mod process;
pub use process::ProcessRequest;
#[cfg(windows)]
pub use process::{spawn_piped, PipedProcess};

mod write_target;
pub use write_target::WriteTarget;

#[cfg(unix)]
mod aliases;
#[cfg(any(windows, test))]
mod launch_refusal;
mod links;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod native;
mod seatbelt;
#[cfg(target_os = "linux")]
pub use linux::{Bwrap, LinuxInterrupts, PipedCommand, TargetEntry};
pub use seatbelt::Seatbelt;

/// Whether `path` holds nothing of the user's: no entry at all, or only the
/// empty directory a running Linux command holds a missing protected name
/// with. An entry that cannot be examined counts as present, and so does a
/// file placeholder, which holds a few Git and credential names.
pub fn vacant(path: &std::path::Path) -> bool {
    match std::fs::symlink_metadata(path) {
        #[cfg(target_os = "linux")]
        Ok(metadata) if metadata.is_dir() => matches!(
            Bwrap::target_entry(path),
            Ok(TargetEntry::Absent | TargetEntry::Placeholder)
        ),
        Ok(_) => false,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

pub mod plan;
#[cfg(target_os = "linux")]
pub mod posix;
#[cfg(any(target_os = "linux", windows))]
pub mod probe;
pub mod receipt;
#[cfg(any(unix, windows, test))]
pub(crate) mod scratch;
#[cfg(windows)]
pub mod windows;

/// A native Windows command line, or POSIX shell source on Linux and macOS.
/// Environment entries are explicit `NAME=VALUE` strings; nothing ambient is
/// merged by the adapter. Debug output deliberately excludes both fields.
#[derive(Clone)]
pub struct ShellRequest {
    pub command_line: String,
    pub working_directory: PathBuf,
    pub environment: Vec<String>,
    pub timeout_ms: u32,
    pub policy: Policy,
}

impl std::fmt::Debug for ShellRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShellRequest")
            .field("working_directory", &self.working_directory)
            .field("timeout_ms", &self.timeout_ms)
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl ShellRequest {
    fn validate(&self) -> Result<(), &'static str> {
        if self.command_line.trim().is_empty()
            || self.command_line.len() > 64 * 1024
            || self.command_line.contains('\0')
        {
            return Err("sandbox command line must contain 1..65536 bytes without NUL");
        }
        if !self.working_directory.is_absolute()
            || self
                .working_directory
                .to_str()
                .is_none_or(|path| path.len() > 32 * 1024 || path.contains('\0'))
            || self.timeout_ms == 0
            || self.timeout_ms > 86_400_000
        {
            return Err("sandbox needs an absolute workdir and a timeout within one day");
        }
        let paths = self
            .policy
            .readable_roots
            .iter()
            .chain(&self.policy.writable_roots)
            .chain(&self.policy.protected_paths)
            .chain(&self.policy.denied_paths);
        if paths.clone().count() > MAX_POLICY_PATHS
            || paths.clone().any(|p| {
                !p.is_absolute()
                    || p.to_str()
                        .is_none_or(|s| s.len() > 32 * 1024 || s.contains('\0'))
            })
        {
            return Err("sandbox policy needs at most 256 absolute Unicode paths");
        }
        self.validate_workdir_visibility()?;
        if self.policy.file_placeholders.len() > MAX_POLICY_PATHS
            || self.policy.file_placeholders.iter().any(|placeholder| {
                placeholder.contents.len() > 4096
                    || !(self.policy.protected_paths.contains(&placeholder.path)
                        || self.policy.denied_paths.contains(&placeholder.path))
            })
        {
            return Err(
                "sandbox file placeholders must be protected or denied paths of at most 4096 bytes",
            );
        }
        for path in &self.policy.writable_roots {
            let resolved =
                std::fs::canonicalize(path).map_err(|_| "sandbox writable root is unavailable")?;
            if resolved.parent().is_none() {
                return Err("sandbox cannot make a filesystem root writable");
            }
        }
        if self.environment.len() > 1024
            || self.environment.iter().map(String::len).sum::<usize>() > 256 * 1024
            || self.environment.iter().any(|entry| {
                entry.contains('\0')
                    || !entry
                        .split_once('=')
                        .is_some_and(|(name, _)| !name.is_empty())
            })
        {
            return Err("sandbox environment is malformed or exceeds its bound");
        }
        Ok(())
    }

    fn validate_workdir_visibility(&self) -> Result<(), &'static str> {
        if self.policy.denied_paths.is_empty() {
            return Ok(());
        }
        let workdir = std::fs::canonicalize(&self.working_directory)
            .map_err(|_| "sandbox workdir is unavailable")?;
        for path in &self.policy.denied_paths {
            let denied = match std::fs::canonicalize(path) {
                Ok(denied) => denied,
                // An existing workdir cannot be beneath a missing directory.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return Err("sandbox cannot resolve a denied path"),
            };
            if workdir.starts_with(denied) {
                return Err("sandbox workdir is private. Choose a workdir outside the service root and protected credential directories");
            }
        }
        Ok(())
    }
}

/// No shell is returned on failure. A launch error may occur after process
/// creation, so the caller must retain its existing cleanup owner.
#[derive(Debug, Clone)]
pub struct SpawnFailure {
    pub enforcement: RealizedEnforcement,
    pub effects_possible: bool,
    pub reason: String,
}

impl SpawnFailure {
    fn refused(reason: impl Into<String>, effects_possible: bool) -> Self {
        Self::for_backend("mxc", reason, effects_possible)
    }

    fn for_backend(backend: &str, reason: impl Into<String>, effects_possible: bool) -> Self {
        let mut reason = reason.into();
        while reason.len() > receipt::MAX_REASON {
            reason.pop();
        }
        Self {
            enforcement: RealizedEnforcement::Degraded {
                backend: backend.into(),
                reason: reason.clone(),
            },
            effects_possible,
            reason,
        }
    }
}

impl std::fmt::Display for SpawnFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}
impl std::error::Error for SpawnFailure {}

/// The one backend seam: policy in, contained child and realized enforcement out.
pub trait ContainedShellSpawner {
    fn spawn(&self, request: &ShellRequest) -> Result<ContainedShell, SpawnFailure>;

    /// Apply only targets approved by the caller's permission owner. The native
    /// adapter retains their identity through binding and the child's lifetime.
    fn spawn_with_write_targets(
        &self,
        request: &ShellRequest,
        targets: &[WriteTarget],
    ) -> Result<ContainedShell, SpawnFailure>;
}

#[derive(Debug, Default)]
pub struct Mxc;

impl ContainedShellSpawner for Mxc {
    fn spawn(&self, request: &ShellRequest) -> Result<ContainedShell, SpawnFailure> {
        self.spawn_with_write_targets(request, &[])
    }

    fn spawn_with_write_targets(
        &self,
        request: &ShellRequest,
        targets: &[WriteTarget],
    ) -> Result<ContainedShell, SpawnFailure> {
        let mut request = request.clone();
        request.policy = write_target::apply_to_policy(&request.policy, targets)
            .map_err(|error| SpawnFailure::refused(error.to_string(), false))?;
        request
            .validate()
            .map_err(|reason| SpawnFailure::refused(reason, false))?;
        #[cfg(windows)]
        {
            native::spawn(&request)
                .map(|child| ContainedShell::new(Box::new(child), targets.to_vec()))
        }
        #[cfg(not(windows))]
        {
            Err(SpawnFailure::refused(
                "MXC native process containment requires Windows",
                false,
            ))
        }
    }
}

pub(crate) trait SandboxChild: Send {
    fn wait(&mut self) -> std::io::Result<i32>;
    fn try_wait(&mut self) -> std::io::Result<Option<i32>>;
    fn kill(&mut self) -> std::io::Result<()>;
    #[cfg(target_os = "linux")]
    fn interrupt(&mut self) -> std::io::Result<()>;
}

#[cfg(target_os = "macos")]
pub(crate) type BoxedChild =
    Box<dyn SandboxChild + Sync + std::panic::UnwindSafe + std::panic::RefUnwindSafe>;
#[cfg(all(not(windows), not(target_os = "macos")))]
pub(crate) type BoxedChild = Box<dyn SandboxChild + Sync>;
#[cfg(windows)]
pub(crate) type BoxedChild = Box<dyn SandboxChild>;

/// Opaque contained process. Blocking methods run on the terminal supervisor's
/// thread; the adapter does not start another runtime or collect tool output.
pub struct ContainedShell {
    child: BoxedChild,
    // Fields drop in declaration order: native child cleanup precedes pins.
    _write_targets: Vec<WriteTarget>,
}

#[cfg(target_os = "macos")]
const _: () = {
    fn assert_traits<T: Send + Sync + std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
    let _ = assert_traits::<ContainedShell>;
};

#[cfg(all(not(windows), not(target_os = "macos")))]
const _: () = {
    fn assert_sync<T: Send + Sync>() {}
    let _ = assert_sync::<ContainedShell>;
};

#[cfg(windows)]
const _: () = {
    fn assert_send<T: Send>() {}
    let _ = assert_send::<ContainedShell>;
};

impl std::fmt::Debug for ContainedShell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContainedShell").finish_non_exhaustive()
    }
}

impl ContainedShell {
    pub(crate) fn new(child: BoxedChild, write_targets: Vec<WriteTarget>) -> Self {
        Self {
            child,
            _write_targets: write_targets,
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn interrupt(&mut self) -> std::io::Result<()> {
        self.child.interrupt()
    }

    /// Available only after native process creation has succeeded.
    pub fn enforcement(&self) -> RealizedEnforcement {
        RealizedEnforcement::PlatformSandbox {
            backend: if cfg!(target_os = "linux") {
                "bwrap"
            } else if cfg!(target_os = "macos") {
                "seatbelt"
            } else {
                "mxc"
            }
            .into(),
        }
    }

    pub fn wait(&mut self) -> std::io::Result<i32> {
        self.child.wait()
    }

    pub fn try_wait(&mut self) -> std::io::Result<Option<i32>> {
        self.child.try_wait()
    }

    pub fn kill(&mut self) -> std::io::Result<()> {
        self.child.kill()
    }
}

#[cfg(test)]
mod tests;
