//! CLI usage text, bounded output formatting, and exit-class mapping.

use std::io::{self, Write};
use std::time::Duration;

use crate::{BoundedOutput, CliLimits, ExitClass, OutputError, OutputMode, RunError, RunReceipt};

/// Report the attested build alongside the crate version.
pub(super) fn version_text() -> String {
    format!(
        "grapt {}\n{}",
        grapt_types::RELEASE_VERSION,
        crate::build_identity::of_running_binary()
    )
}

pub(super) fn print_text(text: &str, limits: CliLimits) -> u8 {
    let mut sink = output_sink(OutputMode::Text, limits);
    match sink.text(text) {
        Ok(()) => ExitClass::Success.code(),
        Err(error) => output_failure(&mut sink, error),
    }
}

pub(super) const USAGE: &str = "\
usage: grapt <command> [options]

commands:
  doctor [--json]
  completions <bash|zsh|fish|powershell>
  recover-sign-in --profile <profile> [--restore-legacy] (Windows)
  update  --from <package-directory> [--prefix <installation>]
  update  --prune [--prefix <installation>]
  revert  [--prefix <installation>] [--profile <profile>]
  uninstall [--prefix <installation>]
  code    [--profile <profile>] [--setup <account-directory>] [repository]
          start coding: the native terminal and its own product together
  init-profile --service <absolute-root> [--from <absolute-account-directory>]
          initialize a new service profile
  login   <provider> [--profile <profile>] [--browser | --no-browser | --key-stdin | --api-key-env <name>] [--json]
  logout  <connection> [--profile <profile>] [--json]
  auth status [--profile <profile>] [--json]
          connect, inspect or disconnect model providers
  status  --service <root> [--json|--jsonl]
  launch  --service <root> --product <binary> [--json|--jsonl]
  service status --service <root>
  service start  --service <root> --product <binary>
  session rename <id> <title> [--service <root> | --remote <https-url> --credential <file>]
          rename an existing Session; defaults to the running default-profile service
  session provision --service <root> --session <id> --agent <id> --model <provider/model>
          --location <directory> --identity-entry <json> --packet-entry <json>
          read the issued StateEngine capability from stdin; requires a running service
  attach  [<connection>] (--session <id> | --resume | --new) [--project <id>] [--json|--jsonl]
  run     [<connection>] [--session <id> | -s <id> | --resume | --continue | -c | --new]
          (<message>... | --prompt <text> | --stdin) [--format default | --json | --jsonl] [--thinking] [--reasoning-effort <level>]
          [--input-id <msg_KEY>] [--background] [--worktree <new-directory>]
  plugin marketplace add <source> [--service <root>]
  plugin install <name@marketplace> [--scope user] [--service <root>]
          install unchanged local Claude prompt skills and commands
  mcp add    <server> --service <root> [--env KEY=VALUE] (--url <url> | -- <command> [args...])
  mcp remove <server> --service <root>
  mcp list   --service <root> [--directory <repository>] [--json]
  mcp login  <server> --service <root> [--client-id <id>] [--scope <scopes>] [--no-browser]
  mcp logout <server> --service <root>
             [--directory <repository>] selects the MCP configuration location
  import mcp --from <claude|codex> --service <root> [--directory <repository>] [--apply]
  import <instructions|skills|hooks> --from <claude|codex> [--service <root>] [--directory <repository>] [--apply]
             copy MCP server definitions into Grapt configuration; dry run by default
  memory [list | show <name> | search <query> | clear (<name> | --all)] [--project <path>] [--service <root>] [--json]
          inspect, search, or remove bounded per-workspace project memory
  documents --help
          extract PDF pages and read or edit Jupyter notebooks
  acp     [<connection>]
  tui     --service <root> (--session <id> | --directory <repository>) [--prompt <text>]
          open the interface on a running service, as a seat launcher does

connection: --service <root> | --remote <https-url> --credential <file>
            | --embedded --service <root> --product <binary>
            omitted: the default profile, starting its service when none runs

Stable exit codes:
  0 success; 1 auth status has no usable connection; 2 invalid command usage
  3 not found (including a logout connection not signed in); 4 operation refused
  10 service discovery failed; 11 incompatible protocol; 12 remote unavailable
  13 authentication failed; 71 child failed; 74 output failed; 130 cancelled
HTTP 404 exits 3; HTTP 401 exits 13; other HTTP 4xx exit 4.
HTTP 5xx and request transport failures exit 12.

Run grapt code --help for first-run setup.
Run grapt update --help for installer options, including Windows portable installs.
See docs/cli-compatibility/MATRIX.md for
the TypeScript CLI surfaces Grapt refuses and why.
";

pub fn command_error_exit(error: &impl core::fmt::Display) -> u8 {
    let mut sink = output_sink(OutputMode::Text, CliLimits::production());
    diagnostic_exit(&mut sink, ExitClass::Usage, error)
}

pub(super) fn remote(error: crate::ApiClientError) -> (ExitClass, String) {
    (ExitClass::from(&error), error.to_string())
}

pub(super) fn output_sink(
    mode: OutputMode,
    limits: CliLimits,
) -> BoundedOutput<io::Stdout, io::Stderr> {
    BoundedOutput::new(io::stdout(), io::stderr(), mode, limits)
}

#[derive(Debug, thiserror::Error)]
#[error("command output could not be written")]
pub(super) struct CommandOutputError(#[source] Box<dyn std::error::Error + Send + Sync>);

/// One bounded text line to the operator. An unconsumed output pipe cannot
/// block signal handling or hold the command forever; the binary exits
/// without joining a refused blocking writer.
pub(super) async fn emit(
    message: String,
    diagnostic: bool,
    limits: CliLimits,
) -> Result<(), CommandOutputError> {
    let writer = tokio::task::spawn_blocking(move || {
        let mut output = output_sink(OutputMode::Text, limits);
        if diagnostic {
            output.diagnostic(&message)
        } else {
            output.text(&message)
        }
    });
    match tokio::time::timeout(Duration::from_secs(5), writer).await {
        Ok(Ok(Ok(()))) => Ok(()),
        Ok(Ok(Err(error))) => Err(CommandOutputError(Box::new(error))),
        Ok(Err(error)) => Err(CommandOutputError(Box::new(error))),
        Err(error) => Err(CommandOutputError(Box::new(error))),
    }
}

/// A JSONL stream ends with the run receipt, so a script resuming a Session
/// reads the exact Session identity and exit class it acted on. `--json`
/// keeps its single response document.
pub(super) fn receipt_exit<O: Write, E: Write>(
    output: &mut BoundedOutput<O, E>,
    receipt: &RunReceipt,
) -> u8 {
    if matches!(output.mode(), OutputMode::Jsonl) {
        if let Err(error) = output.machine(receipt) {
            return output_failure(output, error);
        }
    }
    receipt.exit.code()
}

pub(super) fn run_error_exit<O: Write, E: Write>(
    output: &mut BoundedOutput<O, E>,
    error: &RunError,
) -> u8 {
    if output.mode() != OutputMode::Text {
        if let Some(outcome) = error.budget_outcome() {
            if let Err(error) = output.machine(&outcome) {
                return output_failure(output, error);
            }
        }
    }
    diagnostic_exit(output, error.exit_class(), error)
}

pub(super) fn diagnostic_exit<O: Write, E: Write>(
    output: &mut BoundedOutput<O, E>,
    class: ExitClass,
    error: &impl core::fmt::Display,
) -> u8 {
    if output.diagnostic(&format!("grapt: {error}")).is_err() {
        ExitClass::Output.code()
    } else {
        class.code()
    }
}

pub(super) fn output_failure<O: Write, E: Write>(
    output: &mut BoundedOutput<O, E>,
    error: OutputError,
) -> u8 {
    if !matches!(error, OutputError::BrokenPipe) {
        let _diagnostic_result = output.diagnostic(&format!("grapt: {error}"));
    }
    ExitClass::Output.code()
}

pub(super) fn emit_service<O: Write, E: Write>(
    output: &mut BoundedOutput<O, E>,
    service: &crate::DiscoveredService,
    verb: &str,
) -> Result<(), OutputError> {
    match output.mode() {
        OutputMode::Text => output.text(&format!("{verb} {}", service.endpoint())),
        OutputMode::Json | OutputMode::Jsonl => output.machine(&service.status_receipt()),
    }
}
