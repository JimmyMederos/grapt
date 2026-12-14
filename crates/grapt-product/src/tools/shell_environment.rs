//! Shell tool preparation with its sandbox and write-target custody.
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use grapt_runtime::BoundedToolInput;
use grapt_types::{
    CapabilityId, EffectClass, FilesystemAuthority, PathIdentity, ProgramIdentity,
    RealizedEnforcement, ResolvedCapability, SessionId,
};

use super::{
    decode_input, decode_tool_input, path_text, protected_paths, sandbox, sandbox_access, terminal,
    EffectTarget, PreparationError, PreparedEffect, ShellArguments, EXEC_COMMAND,
    SANDBOX_ACCESS_TOOL, SHELL_TOOL,
};
use crate::shell_environment::Environment as FilteredEnvironment;
use grapt_extensions::CatalogSources;

#[cfg(test)]
mod git_metadata_tests;
#[cfg(test)]
mod tests;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Environment(
    FilteredEnvironment,
    Option<sandbox::Plan>,
    Option<sandbox::msys::Mode>,
    Vec<grapt_sandbox::WriteTarget>,
);

impl std::fmt::Debug for Environment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.0, f)
    }
}

impl Environment {
    pub(crate) fn read(
        service: &Path,
        directory: &Path,
        credentials: &[String],
    ) -> Result<Self, String> {
        let sources =
            CatalogSources::discover(service, directory).map_err(|error| error.to_string())?;
        let filtered =
            FilteredEnvironment::for_agent(std::env::vars_os(), &sources.documents, credentials)?;
        let plan = sandbox::Plan::read(directory, &sources).map_err(|error| {
            let reason = error.to_string();
            sandbox::refusal(&sandbox::degraded(reason.as_str()), &reason)
        })?;
        Ok(Self(filtered, plan, None, Vec::new()))
    }

    fn with_session(mut self, session: &SessionId) -> Result<Self, String> {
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

    pub(in crate::tools) fn sandbox_notes(&self, stderr: &[u8]) -> Vec<String> {
        self.sandbox()
            .map(|plan| plan.notes(stderr))
            .unwrap_or_default()
    }

    pub(in crate::tools) fn msys_executables(&self) -> &[PathBuf] {
        self.2
            .as_ref()
            .map(|mode| std::slice::from_ref(&mode.launch.program))
            .unwrap_or(&[])
    }

    pub(in crate::tools) fn msys_launch(&self) -> Option<&sandbox::msys::Launch> {
        self.2
            .as_ref()
            .filter(|mode| !mode.whole_command)
            .map(|mode| &mode.launch)
    }

    pub(in crate::tools) fn intended(&self) -> RealizedEnforcement {
        if let Some(mode) = &self.2 {
            sandbox::degraded(if mode.session_granted {
                sandbox::msys::SESSION_REASON
            } else {
                sandbox::msys::REASON
            })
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

    fn prepare_msys(
        &mut self,
        command: &str,
        program: &Path,
        arguments: &[String],
        cmd_shell: bool,
        session_granted: bool,
        requested: bool,
    ) -> Result<(), String> {
        if requested && (!cfg!(windows) || self.1.is_none()) {
            return Err("MSYS compatibility permission requires an enabled Windows sandbox".into());
        }
        if self
            .1
            .as_ref()
            .is_some_and(sandbox::Plan::git_metadata_read_only)
        {
            if requested {
                return Err("MSYS compatibility cannot preserve read-only Git metadata; use a contained native command or select a profile that permits Git writes".into());
            }
            // A saved compatibility grant cannot remove an active protection.
            self.2 = None;
            return Ok(());
        }
        #[cfg(any(windows, test))]
        if self.1.is_some() {
            self.2 = if session_granted || requested {
                Some(sandbox::msys::Mode {
                    launch: sandbox::msys::Launch {
                        program: program.to_path_buf(),
                        arguments: arguments.to_vec(),
                    },
                    whole_command: true,
                    session_granted,
                })
            } else {
                sandbox::msys::prepare(command, program, arguments, cmd_shell, &self.0)
                    .map_err(|error| error.to_string())?
                    .map(|launch| sandbox::msys::Mode {
                        launch,
                        whole_command: false,
                        session_granted: false,
                    })
            };
            if self.2.is_some() && !self.3.is_empty() {
                return Err("Sandbox cannot enforce this file grant for an MSYS command".into());
            }
        }
        #[cfg(not(any(windows, test)))]
        let _ = (command, program, arguments, cmd_shell, session_granted);
        Ok(())
    }

    /// The filtered variables a contained command receives.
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
    ) -> Result<Self, String> {
        if self.2.is_some() {
            return Err("Sandbox cannot enforce this file grant for an MSYS command".into());
        }
        let plan = self
            .1
            .as_mut()
            .ok_or("Sandbox is not enabled for this command")?;
        if plan.path_count() >= 128 || !self.3.is_empty() {
            return Err("Sandbox retry exceeds its path bound".into());
        }
        plan.add_write_target(target.path())
            .map_err(|error| error.to_string())?;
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

/// The shell that runs a command line on this host.
#[cfg(windows)]
pub(in crate::tools) fn shell_program() -> Result<PathBuf, ShellProgramError> {
    let root = std::env::var_os("SystemRoot").ok_or(ShellProgramError::MissingSystemRoot)?;
    std::fs::canonicalize(PathBuf::from(root).join("System32/cmd.exe"))
        .map_err(ShellProgramError::Windows)
}

#[cfg(not(windows))]
pub(in crate::tools) fn shell_program() -> Result<PathBuf, ShellProgramError> {
    std::fs::canonicalize("/bin/sh").map_err(ShellProgramError::Posix)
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

pub(super) fn prepare_shell(
    root: &Path,
    service: &Path,
    input: &BoundedToolInput,
    credentials: &[String],
) -> Result<PreparedEffect, String> {
    prepare_shell_with_environment(root, input, Environment::read(service, root, credentials)?)
}

pub(super) fn prepare_session(
    root: &Path,
    service: &Path,
    tool: &str,
    input: &BoundedToolInput,
    credentials: &[String],
    session: &SessionId,
    msys_session_granted: bool,
) -> Result<PreparedEffect, PreparationError> {
    let requested = match tool {
        SHELL_TOOL => decode_tool_input::<ShellArguments>(input)
            .map_err(PreparationError::native)?
            .msys_unconfined
            .unwrap_or(false),
        EXEC_COMMAND => decode_tool_input::<terminal::ExecArguments>(input)
            .map_err(PreparationError::native)?
            .msys_unconfined
            .unwrap_or(false),
        _ => false,
    };
    let environment = Environment::read(service, root, credentials)
        .and_then(|environment| environment.with_session(session))
        .map_err(PreparationError::Existing)?;
    let mut prepared = match tool {
        SHELL_TOOL => prepare_shell_with_environment(root, input, environment)
            .map_err(PreparationError::Existing),
        EXEC_COMMAND => {
            terminal::prepare_exec(root, input, environment).map_err(PreparationError::native)
        }
        SANDBOX_ACCESS_TOOL => sandbox_access::prepare(root, input, environment),
        _ => Err(PreparationError::NotSessionShellTool),
    }?;
    let environment = match &mut prepared.target {
        EffectTarget::Shell {
            command,
            program,
            environment,
        } => {
            // Legacy Windows execution always uses cmd.exe. The fallback
            // parses its one literal command, not cmd's raw argument framing.
            environment
                .prepare_msys(command, program, &[], true, msys_session_granted, requested)
                .map_err(PreparationError::Existing)?;
            prepared.capability = shell_capability(root, command, program, environment);
            environment
        }
        EffectTarget::TerminalExec(spec) => {
            spec.environment
                .prepare_msys(
                    &spec.command,
                    &spec.program,
                    &spec.arguments,
                    spec.cmd_shell,
                    msys_session_granted,
                    requested,
                )
                .map_err(PreparationError::Existing)?;
            if let Some(launch) = spec.environment.msys_launch() {
                spec.program = launch.program.clone();
                spec.arguments = launch.arguments.clone();
                spec.cmd_shell = false;
            }
            prepared.capability = terminal::process_capability(root, spec);
            &mut spec.environment
        }
        _ => return Err(PreparationError::NotSessionShellEffect),
    };
    if !environment.msys_executables().is_empty() {
        prepared.action = grapt_permission::SANDBOX_MSYS_ACTION.into();
    }
    Ok(prepared)
}

fn prepare_shell_with_environment(
    root: &Path,
    input: &BoundedToolInput,
    environment: Environment,
) -> Result<PreparedEffect, String> {
    let args: ShellArguments = decode_input(input)?;
    if args.command.as_str().trim().is_empty() {
        return Err("shell command must not be empty".into());
    }
    let program = shell_program().map_err(|error| error.to_string())?;
    let capability = shell_capability(root, args.command.as_str(), &program, &environment);
    Ok(PreparedEffect {
        target: EffectTarget::Shell {
            command: args.command.as_str().to_owned(),
            program,
            environment,
        },
        capability,
        action: "shell".into(),
        resource: args.command.into_inner(),
    })
}

fn shell_capability(
    root: &Path,
    command: &str,
    program: &Path,
    environment: &Environment,
) -> CapabilityId {
    let root_text = path_text(root);
    let resolved = ResolvedCapability::new(
        EffectClass::ProcessSpawn,
        Some(ProgramIdentity::new(
            PathIdentity::canonical(path_text(
                environment
                    .msys_launch()
                    .map_or(program, |launch| launch.program.as_path()),
            )),
            environment.msys_launch().map_or_else(
                || vec![command.to_owned()],
                |launch| launch.arguments.clone(),
            ),
            PathIdentity::canonical(root_text.clone()),
            environment.names(),
        )),
        environment
            .sandbox()
            .map(sandbox::Plan::filesystem)
            .unwrap_or_else(|| {
                FilesystemAuthority::new(
                    vec![PathIdentity::canonical(root_text.clone())],
                    vec![PathIdentity::canonical(root_text)],
                    protected_paths(root),
                )
            }),
        environment
            .sandbox()
            .map(sandbox::Plan::egress)
            .unwrap_or_default(),
        environment.intended(),
    );
    CapabilityId::derive(&resolved)
}
