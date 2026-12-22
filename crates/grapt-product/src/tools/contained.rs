//! Shell-family preparation: which tool a call names, the environment it
//! runs under, its MSYS fallback and the capability the user approves. Shell,
//! terminal and sandbox-access calls are all prepared here, above the
//! environment, sandbox and terminal they bind together.
use std::path::Path;

use grapt_runtime::BoundedToolInput;
use grapt_types::{
    CapabilityId, EffectClass, FilesystemAuthority, PathIdentity, ProgramIdentity,
    ResolvedCapability, SessionId,
};

use super::shell_environment::{
    shell_program, Environment, ShellEnvironmentError, ShellProgramError,
};
use super::{
    decode_tool_input, path_text, protected_paths, sandbox, sandbox_access, terminal, EffectTarget,
    PreparationError, PreparedEffect, ShellArguments, ToolInputError, EXEC_COMMAND,
    SANDBOX_ACCESS_TOOL, SHELL_TOOL,
};

#[derive(Debug, thiserror::Error)]
pub(super) enum ShellPrepareError {
    #[error("{0}")]
    Environment(#[from] ShellEnvironmentError),
    #[error("{0}")]
    Input(#[from] ToolInputError),
    #[error("shell command must not be empty")]
    EmptyCommand,
    #[error("{0}")]
    Program(#[from] ShellProgramError),
}

pub(super) fn prepare_shell(
    root: &Path,
    service: &Path,
    input: &BoundedToolInput,
    credentials: &[String],
) -> Result<PreparedEffect, ShellPrepareError> {
    prepare_shell_with_environment(root, input, Environment::read(service, root, credentials)?)
}

/// How one Session's shell-family call is prepared.
pub(super) type PrepareSession = fn(
    &Path,
    &Path,
    &str,
    &BoundedToolInput,
    &[String],
    &SessionId,
    bool,
) -> Result<PreparedEffect, PreparationError>;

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
        .map_err(PreparationError::native)?;
    let mut prepared = match tool {
        SHELL_TOOL => prepare_shell_with_environment(root, input, environment)
            .map_err(PreparationError::native),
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
                .map_err(PreparationError::native)?;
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
                .map_err(PreparationError::native)?;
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
) -> Result<PreparedEffect, ShellPrepareError> {
    let args: ShellArguments = decode_tool_input(input)?;
    if args.command.as_str().trim().is_empty() {
        return Err(ShellPrepareError::EmptyCommand);
    }
    let program = shell_program()?;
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
