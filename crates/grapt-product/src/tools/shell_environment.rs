//! The environment a shell-family command runs in: its filtered variables,
//! sandbox plan, MSYS mode and write-target custody, and the host shell.
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use grapt_types::{RealizedEnforcement, SessionId};

use super::sandbox;
use crate::shell_environment::{Environment as FilteredEnvironment, EnvironmentError};
use grapt_extensions::{CatalogError, CatalogSources};

#[derive(Debug, thiserror::Error)]
pub(crate) enum ShellEnvironmentError {
    #[error("{0}")]
    Catalog(#[from] CatalogError),
    #[error("{0}")]
    Filter(#[from] EnvironmentError),
    #[error("{}", sandbox::refusal(&sandbox::degraded(.0.to_string()), &.0.to_string()))]
    SandboxConfig(#[source] sandbox::SandboxConfigError),
    #[error("MSYS compatibility permission requires an enabled Windows sandbox")]
    MsysRequiresWindowsSandbox,
    #[error("MSYS compatibility cannot preserve read-only Git metadata; use a contained native command or select a profile that permits Git writes")]
    MsysGitMetadataReadOnly,
    #[cfg(any(windows, test))]
    #[error("{0}")]
    Msys(#[from] sandbox::msys::MsysError),
    #[error("Sandbox cannot enforce this file grant for an MSYS command")]
    MsysWriteGrantUnsupported,
    #[error("Sandbox is not enabled for this command")]
    SandboxDisabled,
    #[error("Sandbox retry exceeds its path bound")]
    WriteTargetBound,
    #[error("{0}")]
    WriteTarget(#[source] sandbox::SandboxConfigError),
}

#[cfg(test)]
mod git_metadata_tests;
#[cfg(test)]
mod tests;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Environment(
    FilteredEnvironment,
    Option<sandbox::Plan>,
    Option<sandbox::msys::Launch>,
    Vec<grapt_sandbox::WriteTarget>,
);

impl std::fmt::Debug for Environment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.0, f)
    }
}

/// Linux gives the command a private /tmp. Deny mounts also hide host
/// executables even though discovery can read them outside the sandbox.
fn visible_in_sandbox(path: &Path, denied: &[PathBuf]) -> bool {
    !(cfg!(target_os = "linux") && path.starts_with("/tmp"))
        && !denied.iter().any(|root| path.starts_with(root))
}

impl Environment {
    pub(crate) fn read(
        service: &Path,
        directory: &Path,
        credentials: &[String],
    ) -> Result<Self, ShellEnvironmentError> {
        let sources = CatalogSources::discover(service, directory)?;
        let filtered =
            FilteredEnvironment::for_agent(std::env::vars_os(), &sources.documents, credentials)?;
        let plan = sandbox::read_plan(directory, &sources)
            .map_err(ShellEnvironmentError::SandboxConfig)?;
        Ok(Self(filtered, plan, None, Vec::new()))
    }

    pub(in crate::tools) fn with_session(
        mut self,
        session: &SessionId,
    ) -> Result<Self, ShellEnvironmentError> {
        self.0 = self.0.with_session(session)?;
        Ok(self)
    }

    #[cfg(test)]
    pub(crate) fn parent() -> Result<Self, String> {
        Ok(Self(FilteredEnvironment::parent()?, None, None, Vec::new()))
    }

    /// Library unit tests run under `libtest` rather than the `grapt` binary,
    /// so they cannot re-exec the product sandbox helper.
    #[cfg(test)]
    pub(in crate::tools) fn without_sandbox(&mut self) {
        self.1 = None;
    }

    pub(in crate::tools) fn sandbox(&self) -> Option<&sandbox::Plan> {
        self.2.is_none().then_some(self.1.as_ref()).flatten()
    }

    pub(in crate::tools) fn shell_containment(&self) -> grapt_permission::preset::ShellContainment {
        if cfg!(any(target_os = "linux", windows))
            && self.sandbox().is_some_and(|plan| !plan.network_enabled())
        {
            grapt_permission::preset::ShellContainment::Contained
        } else {
            grapt_permission::preset::ShellContainment::Uncontained
        }
    }

    pub(in crate::tools) fn sandbox_notes(
        &self,
        stderr: &[u8],
        end: sandbox::CommandEnd,
    ) -> Vec<String> {
        self.sandbox()
            .map(|plan| plan.notes(stderr, end))
            .unwrap_or_default()
    }

    pub(in crate::tools) fn msys_executables(&self) -> &[PathBuf] {
        self.2
            .as_ref()
            .map(|launch| std::slice::from_ref(&launch.program))
            .unwrap_or(&[])
    }

    /// Why this command asks to leave the sandbox, if it does.
    pub(in crate::tools) fn msys_reason(&self) -> Option<&'static str> {
        self.2.as_ref().map(|launch| launch.reason)
    }

    /// The program to start without its shell, and the text to give it.
    pub(in crate::tools) fn msys_launch(&self) -> Option<(&Path, &str)> {
        let launch = self.2.as_ref()?;
        Some((&launch.program, launch.tail.as_deref()?))
    }

    pub(in crate::tools) fn intended(&self) -> RealizedEnforcement {
        if let Some(launch) = &self.2 {
            sandbox::degraded(launch.reason)
        } else {
            self.1
                .as_ref()
                .map(sandbox::Plan::intended)
                .unwrap_or(RealizedEnforcement::HarnessOnly)
        }
    }

    pub(in crate::tools) fn pending_receipt(&self) -> sandbox::Receipt {
        if self.2.is_none() {
            sandbox::Receipt::pending(self.1.is_some())
        } else {
            sandbox::Receipt {
                enforcement: self.intended(),
                ran: Some(false),
            }
        }
    }

    pub(in crate::tools) fn prepare_msys(
        &mut self,
        command: &str,
        program: &Path,
        cmd_shell: bool,
        session_granted: bool,
        requested: bool,
    ) -> Result<(), ShellEnvironmentError> {
        if requested && (!cfg!(windows) || self.1.is_none()) {
            return Err(ShellEnvironmentError::MsysRequiresWindowsSandbox);
        }
        if self
            .1
            .as_ref()
            .is_some_and(sandbox::Plan::git_metadata_read_only)
        {
            if requested {
                return Err(ShellEnvironmentError::MsysGitMetadataReadOnly);
            }
            // A saved compatibility grant cannot remove an active protection.
            self.2 = None;
            return Ok(());
        }
        #[cfg(any(windows, test))]
        if self.1.is_some() {
            self.2 = if session_granted || requested {
                Some(sandbox::msys::Launch {
                    program: program.to_path_buf(),
                    tail: None,
                    reason: if session_granted {
                        sandbox::msys::SESSION_REASON
                    } else {
                        sandbox::msys::REQUESTED_REASON
                    },
                })
            } else {
                sandbox::msys::prepare(command, program, cmd_shell, &self.0)?
            };
            if self.2.is_some() && !self.3.is_empty() {
                return Err(ShellEnvironmentError::MsysWriteGrantUnsupported);
            }
        }
        #[cfg(not(any(windows, test)))]
        let _ = (command, program, cmd_shell, session_granted);
        Ok(())
    }

    /// A sibling started by absolute path need not be on the agent's PATH.
    /// Fail closed on relative entries, unreadable paths and earlier shadows.
    /// The installed bin/se launcher selects a version at invocation time.
    /// Neither its path nor a symlink to it proves it runs this exact payload.
    /// Windows command lookup also consults the working directory and PATHEXT,
    /// so only advertise MCP there.
    pub(crate) fn calls_stateengine(&self, program: &Path) -> bool {
        if cfg!(windows) || !program.is_absolute() {
            return false;
        }
        let Some((_, path)) = self.iter().find(|(key, _)| *key == "PATH") else {
            return false;
        };
        for directory in std::env::split_paths(path).take(1024) {
            if !directory.is_absolute() {
                return false;
            }
            let candidate = directory.join("se");
            match std::fs::symlink_metadata(&candidate) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return false,
                Ok(file) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        if file.permissions().mode() & 0o111 == 0 {
                            return false;
                        }
                    }
                    if !file.is_file() || candidate != program {
                        return false;
                    }
                    return self.sandbox().is_none_or(|plan| {
                        // Check both spellings: a visible alias can resolve
                        // into a private mount or a denied credential store.
                        let denied = plan.policy().denied_paths;
                        visible_in_sandbox(program, &denied)
                            && program
                                .canonicalize()
                                .is_ok_and(|path| visible_in_sandbox(&path, &denied))
                    });
                }
            }
        }
        false
    }

    /// The filtered variables a contained command receives.
    #[cfg(any(windows, target_os = "linux"))]
    pub(in crate::tools) fn vars(&self) -> &FilteredEnvironment {
        &self.0
    }

    pub(in crate::tools) fn write_targets(&self) -> &[grapt_sandbox::WriteTarget] {
        &self.3
    }

    /// Retained terminal records keep names, while the startup owner keeps pins.
    pub(in crate::tools) fn release_write_targets(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.3)
            .into_iter()
            .map(|target| target.path().to_path_buf())
            .collect()
    }

    pub(in crate::tools) fn with_write_target(
        mut self,
        target: grapt_sandbox::WriteTarget,
    ) -> Result<Self, ShellEnvironmentError> {
        if self.2.is_some() {
            return Err(ShellEnvironmentError::MsysWriteGrantUnsupported);
        }
        let plan = self
            .1
            .as_mut()
            .ok_or(ShellEnvironmentError::SandboxDisabled)?;
        if plan.path_count() >= 128 || !self.3.is_empty() {
            return Err(ShellEnvironmentError::WriteTargetBound);
        }
        plan.add_write_target(target.path())
            .map_err(ShellEnvironmentError::WriteTarget)?;
        self.3.push(target);
        Ok(self)
    }

    pub(in crate::tools) fn names(&self) -> Vec<String> {
        self.0.names()
    }

    pub(in crate::tools) fn iter(&self) -> impl Iterator<Item = (&OsStr, &OsStr)> {
        self.0.iter()
    }
}

/// The shell that runs a command line on this host, as the model is told.
#[cfg(windows)]
pub(in crate::tools) fn host_shell() -> &'static str {
    "cmd.exe"
}

/// bash where it is installed, since most command lines are written for it.
/// Settled once: what the model is told, at the head of its prompt, then
/// neither changes nor names another shell than the one that runs.
#[cfg(not(windows))]
pub(in crate::tools) fn host_shell() -> &'static str {
    static SHELL: std::sync::OnceLock<&str> = std::sync::OnceLock::new();
    SHELL.get_or_init(|| bash_or_sh(BASH))
}

#[cfg(not(windows))]
const BASH: &str = "/bin/bash";

#[cfg(not(windows))]
fn bash_or_sh(bash: &'static str) -> &'static str {
    use std::os::unix::fs::PermissionsExt;
    let runs = |file: std::fs::Metadata| file.is_file() && file.permissions().mode() & 0o111 != 0;
    match std::fs::metadata(bash).is_ok_and(runs) {
        true => bash,
        false => "/bin/sh",
    }
}

/// What [`shell_program`] is given to run `command` and nothing before it.
/// Unlike sh, bash reads a file `BASH_ENV` names, and `.bashrc` when it takes
/// itself for a remote login; approving a command approves neither.
pub(in crate::tools) fn shell_arguments(command: &str) -> Vec<&str> {
    #[cfg(windows)]
    return vec!["/D", "/S", "/C", command];
    #[cfg(not(windows))]
    match host_shell() {
        BASH => vec!["--norc", "-p", "-c", command],
        _ => vec!["-c", command],
    }
}

/// The program [`host_shell`] names.
#[cfg(windows)]
pub(in crate::tools) fn shell_program() -> Result<PathBuf, ShellProgramError> {
    let root = std::env::var_os("SystemRoot").ok_or(ShellProgramError::MissingSystemRoot)?;
    std::fs::canonicalize(PathBuf::from(root).join("System32/cmd.exe"))
        .map_err(ShellProgramError::Windows)
}

#[cfg(not(windows))]
pub(in crate::tools) fn shell_program() -> Result<PathBuf, ShellProgramError> {
    std::fs::canonicalize(host_shell()).map_err(ShellProgramError::Posix)
}

#[derive(Debug, thiserror::Error)]
pub(in crate::tools) enum ShellProgramError {
    #[cfg(windows)]
    #[error("SystemRoot is unavailable for the shell adapter")]
    MissingSystemRoot,
    #[cfg(windows)]
    #[error("Windows shell could not be resolved: {0}")]
    Windows(#[source] std::io::Error),
    #[cfg(not(windows))]
    #[error("POSIX shell could not be resolved: {0}")]
    Posix(#[source] std::io::Error),
}
