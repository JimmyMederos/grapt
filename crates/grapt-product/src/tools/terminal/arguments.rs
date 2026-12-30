use crate::tools::*;
use grapt_permission::command_safety::ResolvedTerminal;

const MAX_LIFETIME_MS: u64 = 24 * 60 * 60 * 1000;

tool_arguments! {
    pub(in crate::tools) struct ExecArguments => EXEC_COMMAND {
        required cmd: NonEmptyString,
        optional description: ToolDescription,
        optional workdir: NonEmptyString,
        optional shell: NonEmptyString,
        optional login: bool,
        optional tty: bool,
        optional yield_time_ms: BoundedU64<250, 30_000>,
        optional timeout_ms: BoundedU64<1, MAX_LIFETIME_MS>,
        optional max_output_tokens: BoundedU64<1, 16_384>,
        optional msys_unconfined: bool,
    }
}

tool_arguments! {
    pub(in crate::tools) struct StdinArguments => WRITE_STDIN {
        required session_id: NonEmptyString,
        optional chars: String,
        optional return_on_output: bool,
        optional yield_time_ms: BoundedU64<250, 300_000>,
        optional max_output_tokens: BoundedU64<1, 16_384>,
        optional cursor: OutputCursor,
    }
}

/// The output_cursor the most recent terminal response returned. Opaque: it
/// is echoed back unchanged to continue past observed output, never computed
/// from page lengths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OutputCursor(u64);

impl OutputCursor {
    const fn get(self) -> u64 {
        self.0
    }
}

impl<'de> Deserialize<'de> for OutputCursor {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(Self(u64::deserialize(deserializer)?))
    }
}

impl ProviderFieldSchema for OutputCursor {
    fn provider_schema() -> serde_json::Value {
        serde_json::json!({"type": "integer", "minimum": 0,
            "maximum": JSON_SAFE_INTEGER_MAX,
            "description": "Opaque. Pass back exactly the output_cursor from the most recent response to continue; do not add page lengths or compute it."})
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tools) struct GrantLease {
    pub(super) project: ProjectId,
    pub(super) generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tools) struct ExecSpec {
    pub origin: Option<super::recovery::Origin>,
    pub grant: Option<GrantLease>,
    pub command: String,
    pub program: PathBuf,
    pub arguments: Vec<String>,
    pub environment: shell_environment::Environment,
    pub cmd_shell: bool,
    pub login: bool,
    pub cwd: PathBuf,
    pub tty: bool,
    pub wait_ms: u64,
    pub timeout_ms: u64,
    pub page_bytes: usize,
}

#[derive(Debug, Clone)]
pub(in crate::tools) struct StdinSpec {
    pub operation: grapt_types::OperationId,
    pub chars: String,
    pub return_on_output: bool,
    pub wait_ms: u64,
    pub page_bytes: usize,
    pub cursor: Option<u64>,
    /// The input line this write was decided against; `None` until decided.
    pub line: Option<InputLine>,
    /// What this write is approved as, with the terminal's own directory kept
    /// apart from the input; `None` until bound to a live entry.
    pub resolved: Option<Arc<ResolvedTerminal>>,
    /// Whether the target terminal runs under an offline OS sandbox; defaults
    /// to uncontained (fail-closed) until bound to a live entry.
    pub shell_containment: grapt_permission::preset::ShellContainment,
}

/// The unfinished terminal input line a write was decided against, and the
/// line it leaves once delivered. `None` is input too long or too uncertain
/// to keep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tools) struct InputLine {
    pub before: Option<String>,
    pub after: Option<String>,
}

fn page_bytes(tokens: Option<BoundedU64<1, 16_384>>) -> usize {
    (tokens.map(BoundedU64::get).unwrap_or(10_000) as usize * 4).clamp(4, 64 * 1024)
}

pub(super) fn decode_exec(
    root: &Path,
    input: &BoundedToolInput,
    environment: shell_environment::Environment,
) -> Result<ExecSpec, TerminalInputError> {
    let args: ExecArguments = decode_tool_input(input)?;
    let _ = args.description;
    if args.cmd.as_str().contains('\0') {
        return Err(TerminalInputError::NulCommand);
    }
    if args.cmd.as_str().trim().is_empty() || args.cmd.as_str().len() > 64 * 1024 {
        return Err(TerminalInputError::InvalidCommandLength);
    }
    let cwd = match args.workdir {
        Some(path) => {
            resolve_existing(root, path.as_str(), false).map_err(TerminalInputError::Workdir)?
        }
        None => std::fs::canonicalize(root).map_err(TerminalInputError::WorkspaceUnreadable)?,
    };
    if !cwd.is_dir() {
        return Err(TerminalInputError::WorkdirNotDirectory);
    }
    let login = args.login.unwrap_or(false);
    let (program, arguments, cmd_shell) = super::command::resolve(
        args.shell.as_ref().map(NonEmptyString::as_str),
        args.cmd.as_str(),
        login,
        &environment,
    )?;
    Ok(ExecSpec {
        origin: None,
        grant: None,
        command: args.cmd.into_inner(),
        program,
        arguments,
        environment,
        cmd_shell,
        login,
        cwd,
        tty: args.tty.unwrap_or(false),
        wait_ms: args.yield_time_ms.map(BoundedU64::get).unwrap_or(10_000),
        timeout_ms: args
            .timeout_ms
            .map(BoundedU64::get)
            .unwrap_or(MAX_LIFETIME_MS),
        page_bytes: page_bytes(args.max_output_tokens),
    })
}

pub(super) fn decode_stdin(input: &BoundedToolInput) -> Result<StdinSpec, TerminalInputError> {
    let args: StdinArguments = decode_tool_input(input)?;
    let operation = grapt_types::OperationId::new(args.session_id.into_inner())
        .ok_or(TerminalInputError::InvalidOperation)?;
    let chars = args.chars.unwrap_or_default();
    if chars.len() > 64 * 1024 {
        return Err(TerminalInputError::StdinTooLarge);
    }
    let return_on_output = args.return_on_output.unwrap_or(false);
    let requested = args.yield_time_ms.map(BoundedU64::get);
    let wait_ms = if chars.is_empty() {
        let minimum = if return_on_output { 250 } else { 5_000 };
        requested.unwrap_or(5_000).clamp(minimum, 300_000)
    } else {
        requested.unwrap_or(250).clamp(250, 30_000)
    };
    Ok(StdinSpec {
        operation,
        chars,
        return_on_output,
        wait_ms,
        page_bytes: page_bytes(args.max_output_tokens),
        cursor: args.cursor.map(OutputCursor::get),
        line: None,
        resolved: None,
        shell_containment: grapt_permission::preset::ShellContainment::Uncontained,
    })
}

pub(in crate::tools) fn prepare_exec(
    root: &Path,
    input: &BoundedToolInput,
    environment: shell_environment::Environment,
) -> Result<PreparedEffect, TerminalInputError> {
    let spec = decode_exec(root, input, environment)?;
    let resource = permission_resource(&spec);
    Ok(PreparedEffect {
        capability: process_capability(root, &spec),
        target: EffectTarget::TerminalExec(spec),
        action: "shell".into(),
        resource,
    })
}

pub(in crate::tools) fn permission_resource(spec: &ExecSpec) -> String {
    spec.resolved().resource().to_owned()
}

/// The directory and shell `target`'s resolver settled, for the calls whose
/// resource names them.
pub(in crate::tools) fn resolved(target: &EffectTarget) -> Option<Arc<ResolvedTerminal>> {
    match target {
        EffectTarget::TerminalExec(spec) => Some(spec.resolved()),
        EffectTarget::TerminalStdin(spec) => spec.resolved.clone(),
        _ => None,
    }
}

pub(in crate::tools) fn process_capability(root: &Path, spec: &ExecSpec) -> CapabilityId {
    let mut env = spec.environment.names();
    if spec.tty {
        env.push("TERM".into());
    }
    let program = ProgramIdentity::new(
        PathIdentity::canonical(path_text(&spec.program)),
        spec.arguments.clone(),
        PathIdentity::canonical(path_text(&spec.cwd)),
        env,
    );
    sandbox_process_capability(root, program, &spec.environment)
}

#[derive(Debug, thiserror::Error)]
pub(in crate::tools) enum TerminalInputError {
    #[error("exec_command cmd must not contain NUL bytes")]
    NulCommand,
    #[error("exec_command cmd must contain 1..65536 bytes of shell source")]
    InvalidCommandLength,
    #[error("exec_command workdir must be a workspace directory")]
    WorkdirNotDirectory,
    #[error("invalid terminal session_id")]
    InvalidOperation,
    #[error("write_stdin chars exceeds 64 KiB")]
    StdinTooLarge,
    #[error("{0}")]
    Input(#[from] ToolInputError),
    #[error("workspace is unreadable: {0}")]
    WorkspaceUnreadable(#[source] std::io::Error),
    #[error("{0}")]
    Workdir(#[source] crate::tools::paths::ResolveError),
    #[error("{0}")]
    Command(#[from] super::command::CommandError),
}

impl ExecSpec {
    /// What this call is approved as, with its resolved paths kept apart from
    /// the command.
    pub(in crate::tools) fn resolved(&self) -> Arc<ResolvedTerminal> {
        Arc::new(ResolvedTerminal::new(
            &self.command,
            &path_text(&self.cwd),
            Some(&path_text(&self.program)),
            &format!("login: {}\nterminal: {}", self.login, self.tty),
        ))
    }

    /// A command prefix does not authorize startup profiles or another executable.
    pub(in crate::tools) fn prefix_grants(&self) -> bool {
        let native_arguments =
            self.arguments == crate::tools::shell_environment::shell_arguments(&self.command);
        let native_invocation = native_arguments && self.cmd_shell == cfg!(windows);
        native_invocation
            && crate::tools::shell_environment::shell_program()
                .is_ok_and(|program| program == self.program)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;

    fn decode(mut args: serde_json::Value) -> Result<StdinSpec, Box<dyn std::error::Error>> {
        args["session_id"] = "op_wait".into();
        let input = BoundedToolInput::new(serde_json::to_vec(&args)?)?;
        Ok(decode_stdin(&input)?)
    }

    #[test]
    fn stdin_wait_bounds() -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(decode(json!({"yield_time_ms":250}))?.wait_ms, 5_000);
        for (ready, ms, wait) in [
            (false, 1_000, 5_000),
            (false, 300_000, 300_000),
            (true, 250, 250),
            (true, 1_000, 1_000),
            (true, 300_000, 300_000),
        ] {
            let spec = decode(json!({"return_on_output":ready, "yield_time_ms":ms}))?;
            assert_eq!((spec.return_on_output, spec.wait_ms), (ready, wait));
        }
        let mut args = json!({"return_on_output":true});
        assert_eq!(decode(args.clone())?.wait_ms, 5_000);
        args["chars"] = "x".into();
        assert_eq!(decode(args.clone())?.wait_ms, 250);
        args["yield_time_ms"] = 300_000.into();
        assert_eq!(decode(args)?.wait_ms, 30_000);
        Ok(())
    }

    #[test]
    fn advertised_integer_bounds_do_not_narrow_returned_terminal_cursors(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for cursor in [0, 1_u64 << 53, u64::MAX] {
            let spec = decode(json!({"cursor": cursor}))?;
            assert_eq!(spec.cursor, Some(cursor));
        }
        Ok(())
    }
}
