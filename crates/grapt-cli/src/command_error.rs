//! Errors in the command argument grammar.
use crate::compatibility::Refusal;
use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CommandError {
    #[error(
        "a command is required: status, launch, attach, run, service, session, mcp, import, or acp (start the native terminal with grapt or grapt code; see grapt --help)"
    )]
    MissingCommand,
    #[error("usage: grapt doctor [--json]")]
    DoctorUsage,
    #[error("usage: grapt completions <bash|zsh|fish|powershell>")]
    CompletionsUsage,
    #[error(transparent)]
    ServiceTier(grapt_types::service_tier::InvalidServiceTier),
    #[error("--service-tier requires --ephemeral with its own provider service; use GRAPT_SERVICE_TIER when launching a persistent service")]
    ServiceTierTarget,
    #[error("--tool-lens: {0}")]
    ToolLens(grapt_types::tool_lens::InvalidLensSelection),
    #[error("--tool-lens requires --ephemeral with its own provider service; set GRAPT_TOOL_LENS=auto|off|canonical|anthropic|google|muse|openai|openai-shell when launching a persistent service")]
    ToolLensTarget,
    #[error("--context-compiler: {0}")]
    ContextCompiler(grapt_types::request_cache::InvalidContextCompilerMode),
    #[error("--context-compiler requires --embedded (or --ephemeral) with its own product process; set GRAPT_CONTEXT_COMPILER=on|compiler|off|baseline when launching a persistent service")]
    ContextCompilerTarget,
    #[error("{0}")]
    Mcp(&'static str),
    #[error("{0}")]
    Documents(&'static str),
    #[error("{0}")]
    Memory(&'static str),
    #[error("{0}")]
    Plugin(&'static str),
    #[error("{0}")]
    Import(&'static str),
    #[error("{0}")]
    Login(&'static str),
    #[error("`{}` is not part of the Grapt CLI contract: {}", .0.surface, .0.reason)]
    Unsupported(Refusal),
    #[error("--format accepts default or json, not {0:?}")]
    Format(String),
    #[error("unknown command {0:?}")]
    UnknownCommand(String),
    #[error("unknown option {0:?}")]
    UnknownOption(String),
    #[error("option {0} requires a value")]
    MissingValue(&'static str),
    #[error("option {0} appeared more than once")]
    Duplicate(&'static str),
    #[error("exactly one connection mode must be selected")]
    ConnectionMode,
    #[error("{0}")]
    Selection(&'static str),
    #[error("--model and --agent require a new session; omit --session, --continue and --fork")]
    SelectionTarget,
    #[error("exactly one session selector must be selected")]
    SessionSelector,
    #[error("run requires exactly one prompt argument or --stdin")]
    PromptSource,
    #[error("a run accepts at most four --file and --image attachments combined")]
    AttachmentCount,
    #[error("--output-schema requires a foreground run without --resident")]
    OutputSchemaTarget,
    #[error("--output-schema prints the validated JSON alone and cannot be combined with --json or --jsonl")]
    OutputSchemaFormat,
    #[error("title must be a nonempty printable line of at most 100 characters")]
    Title,
    #[error("usage: grapt session rename <id> <title> [--service <root> | --remote <https-url> --credential <file>]")]
    RenameArguments,
    #[error("--fork requires --continue or --session")]
    ForkTarget,
    #[error("--input-id requires an exact --session and cannot be combined with --fork")]
    InputIdTarget,
    #[error("--input-id must be a valid msg_ identity")]
    InvalidInputId,
    #[error(
        "--ephemeral requires a new foreground headless run with --embedded --service <existing-provider-profile> --product <binary>; no existing session, project, fork, background, resident or worktree"
    )]
    EphemeralTarget,
    #[error(
        "--worktree requires a new session on a local service (no --session, --continue, --fork or --remote)"
    )]
    WorktreeTarget,
    #[error(
        "--background requires a persistent service and cannot answer permissions with --auto or --dangerously-skip-permissions"
    )]
    BackgroundTarget,
    #[error("--max-steps requires an integer from 1 to 4294967295 and cannot be combined with --resident")]
    MaxSteps,
    #[error("--max-budget-usd must be a finite positive USD amount")]
    MaxBudgetUsd,
    #[error("--max-budget-usd requires a foreground run without --resident")]
    BudgetTarget,
    #[error(
        "--background-timeout must be a duration from 1s to 120m (for example 10m, 30m, 1h, 2h)"
    )]
    BackgroundTimeout,
    #[error("--background-timeout cannot be combined with --ephemeral or --bidi-stdio")]
    BackgroundTimeoutTarget,
    #[error("--resident requires --jsonl and cannot be combined with --background")]
    ResidentOutput,
    #[error("--bidi-stdio requires --jsonl and cannot be combined with a prompt, --stdin, --background, --resident, --ephemeral, --output-schema, --max-steps, --max-budget-usd, --background-timeout, --input-id, --file, or --image")]
    BidiStdioTarget,
    #[error("session identity is invalid")]
    InvalidSession,
    #[error("project identity is invalid")]
    InvalidProject,
    #[error("argument {argument} is {found} bytes; maximum is {maximum}")]
    ArgumentTooLong {
        argument: &'static str,
        maximum: usize,
        found: usize,
    },
}
