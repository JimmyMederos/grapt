//! A deliberately small, closed command grammar.

mod arg_bound {
    //! Shared byte bounds for CLI arguments.
    use crate::command_error::CommandError;

    pub(super) fn check_len(
        argument: &'static str,
        value: &str,
        maximum: usize,
    ) -> Result<(), CommandError> {
        if value.len() > maximum {
            return Err(CommandError::ArgumentTooLong {
                argument,
                maximum,
                found: value.len(),
            });
        }
        Ok(())
    }
}
pub mod completions;
pub mod documents;
pub mod ephemeral;
pub mod help;
pub mod import;
pub mod login;
pub mod mcp;
pub mod memory;
mod options;
mod parse;
pub mod plugin;
pub(crate) mod provision;
mod session;
pub mod terminal;

use std::path::PathBuf;

use grapt_types::service_tier::ServiceTier;
use grapt_types::{MessageId, ProjectId, SessionId};

use crate::compatibility;
pub use crate::{command_error::CommandError, connection_choice::ConnectionChoice};
use options::{
    connection, output_mode, parse_options, reject_non_output, selector, validate_title,
};
use parse::{parse_acp, parse_attach, parse_launch, parse_run, parse_service, parse_status};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    Text,
    Json,
    Jsonl,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionSelector {
    New,
    /// An exact Session, optionally bound to the project it must belong to.
    Id {
        session: SessionId,
        project: Option<ProjectId>,
    },
    ResumeLast {
        project: Option<ProjectId>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptSource {
    Argument(String),
    Stdin,
    BidiStdio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceAction {
    /// Prints the service URL, or `stopped`.
    Status,
    /// Ensures the service and prints its URL.
    Start,
}

/// The permission presets a run may choose, strictest first, as the product
/// names them (`--inspect`, `--author`, `--maintainer`).
pub const PRESETS: [&str; 4] = ["inspect", "author", "maintainer", "bypass"];

fn choose_preset(selected: &mut Option<&'static str>, name: &'static str) {
    let rank = |name: &str| PRESETS.iter().position(|preset| *preset == name);
    if selected.is_none_or(|held| rank(name) < rank(held)) {
        *selected = Some(name);
    }
}

/// How a run answers the permission requests its turn raises, as the
/// TypeScript CLI's client-side auto-reply did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, PartialOrd, Ord)]
pub enum AutoReply {
    /// Leave every request to another client.
    #[default]
    Off,
    /// `--auto` / `--yolo`: approve each request once, except one that would
    /// remove a file from its path (delete or move), which is refused.
    Auto,
    /// `--dangerously-skip-permissions`: approve every request once.
    Everything,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    Documents(documents::DocumentsCommand),
    Mcp(mcp::McpCommand),
    Memory(memory::MemoryCommand),
    Plugin(plugin::PluginCommand),
    Import(import::ImportCommand),
    Help,
    FocusedHelp(help::Topic),
    Version,
    Doctor {
        json: bool,
    },
    Completions(completions::Shell),
    SessionProvision(provision::ProvisionCommand),
    Connections(login::ConnectionCommand),
    SessionRename {
        connection: Option<ConnectionChoice>,
        session: SessionId,
        title: String,
    },
    Service {
        action: ServiceAction,
        service_root: PathBuf,
        product_binary: Option<PathBuf>,
    },
    ServiceStatus {
        service_root: PathBuf,
        output: OutputMode,
    },
    Launch {
        service_root: PathBuf,
        product_binary: PathBuf,
        output: OutputMode,
    },
    Attach {
        connection: ConnectionChoice,
        selector: SessionSelector,
        output: OutputMode,
    },
    Run {
        connection: ConnectionChoice,
        selector: SessionSelector,
        prompt: PromptSource,
        /// Caller-owned identity for the initial prompt only.
        input_id: Option<MessageId>,
        images: Vec<PathBuf>,
        files: Vec<PathBuf>,
        output_schema: Option<String>,
        /// The run's Session title, when `--title` chose one.
        title: Option<String>,
        output: OutputMode,
        /// Also render reasoning in text mode (`--thinking`).
        reasoning: bool,
        reasoning_effort: Option<String>,
        service_tier: Option<ServiceTier>,
        tool_lens: Option<grapt_types::tool_lens::LensSelection>,
        context_compiler: Option<grapt_types::request_cache::ContextCompilerMode>,
        selection: crate::StartupSelection,
        max_steps: Option<std::num::NonZeroU32>,
        max_budget_usd: Option<grapt_types::UsdLimit>,
        background_timeout: Option<grapt_types::BackgroundTimeout>,
        /// Fork the selected Session and run in the child (`--fork`).
        fork: bool,
        /// Keep session and harness state in memory for this foreground run.
        ephemeral: bool,
        background: bool,
        resident: bool,
        worktree: Option<PathBuf>,
        /// The Session's permission preset, when a flag chose one.
        preset: Option<&'static str>,
        session_mode: Option<grapt_types::SessionMode>,
        auto: AutoReply,
    },
    Acp {
        connection: ConnectionChoice,
    },
}

impl CliCommand {
    pub fn parse<I, S>(arguments: I) -> Result<Self, CommandError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut arguments = arguments.into_iter().map(Into::into);
        let command = arguments.next().ok_or(CommandError::MissingCommand)?;
        let rest = arguments.collect::<Vec<_>>();
        if let Some(topic) = help::parse(&command, &rest) {
            return Ok(CliCommand::FocusedHelp(topic));
        }
        match command.as_str() {
            "--help" | "-h" | "help" => Ok(CliCommand::Help),
            "--version" if rest.is_empty() => Ok(CliCommand::Version),
            "doctor" => match rest.as_slice() {
                [] => Ok(Self::Doctor { json: false }),
                [flag] if flag == "--json" => Ok(Self::Doctor { json: true }),
                _ => Err(CommandError::DoctorUsage),
            },
            "completions" => match rest.as_slice() {
                [shell] => shell.parse().map(Self::Completions),
                _ => Err(CommandError::CompletionsUsage),
            },
            "session" => match rest.first().map(String::as_str) {
                Some("rename") => session::rename(&rest[1..]),
                _ => provision::ProvisionCommand::parse(&rest).map(CliCommand::SessionProvision),
            },
            "status" => parse_status(&rest),
            "launch" => parse_launch(&rest),
            "attach" => parse_attach(&rest),
            "run" => parse_run(&rest),
            "documents" => documents::parse(&rest).map(Self::Documents),
            "memory" if rest.len() == 1 && rest[0] == "help" => {
                Ok(Self::FocusedHelp(help::Topic::Memory))
            }
            "memory" => memory::parse(&rest).map(Self::Memory),
            "mcp"
                if rest.first().is_some_and(|value| {
                    matches!(
                        value.as_str(),
                        "list" | "add" | "remove" | "login" | "logout"
                    )
                }) =>
            {
                mcp::parse(&rest).map(Self::Mcp)
            }
            "mcp" if rest.len() == 1 && matches!(rest[0].as_str(), "--help" | "-h" | "help") => {
                Ok(CliCommand::Help)
            }
            "import" if rest.len() == 1 && matches!(rest[0].as_str(), "--help" | "-h" | "help") => {
                Ok(CliCommand::Help)
            }
            "import" => import::parse(&rest).map(Self::Import),
            "plugin"
                if rest.first().is_none_or(|value| {
                    matches!(
                        value.as_str(),
                        "marketplace" | "install" | "--help" | "-h" | "help"
                    )
                }) =>
            {
                plugin::parse(&rest).map(|command| command.map_or(Self::Help, Self::Plugin))
            }
            "login" => login::parse(&rest).map(Self::Connections),
            "logout" => login::operator("logout", &rest).map(Self::Connections),
            "auth"
                if rest
                    .first()
                    .is_none_or(|value| value == "status" || value.starts_with('-')) =>
            {
                login::operator("auth", &rest).map(Self::Connections)
            }
            "service" => parse_service(&rest),
            "acp" => parse_acp(&rest),
            other => Err(match compatibility::command(other, None) {
                Some(refusal) => CommandError::Unsupported(refusal),
                // The oracle's default command took flags and a directory.
                None if other.starts_with('-') => {
                    CommandError::Unsupported(compatibility::interactive())
                }
                None => CommandError::UnknownCommand(command),
            }),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Flag {
    Embedded,
    Resume,
    NewSession,
    Stdin,
    Json,
    Jsonl,
    Thinking,
    Fork,
    Ephemeral,
    Background,
    Resident,
    BidiStdio,
}

/// Per-run execution bounds parsed from `grapt run` flags.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct RunLimits {
    max_steps: Option<std::num::NonZeroU32>,
    max_budget_usd: Option<grapt_types::UsdLimit>,
    background_timeout: Option<grapt_types::BackgroundTimeout>,
}

impl RunLimits {
    fn is_empty(&self) -> bool {
        self.max_steps.is_none()
            && self.max_budget_usd.is_none()
            && self.background_timeout.is_none()
    }

    fn validate_run(&self, background: bool, resident: bool) -> Result<(), CommandError> {
        if self.max_steps.is_some() && resident {
            return Err(CommandError::MaxSteps);
        }
        if self.max_budget_usd.is_some() && (background || resident) {
            return Err(CommandError::BudgetTarget);
        }
        Ok(())
    }
}

/// Per-run service-process overrides parsed from `grapt run` flags.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct RunOverrides {
    service_tier: Option<ServiceTier>,
    tool_lens: Option<grapt_types::tool_lens::LensSelection>,
    context_compiler: Option<grapt_types::request_cache::ContextCompilerMode>,
}

impl RunOverrides {
    fn is_empty(&self) -> bool {
        self.service_tier.is_none() && self.tool_lens.is_none() && self.context_compiler.is_none()
    }
}

#[derive(Default)]
struct Parsed {
    flags: std::collections::BTreeSet<Flag>,
    service_root: Option<PathBuf>,
    product_binary: Option<PathBuf>,
    remote: Option<String>,
    credential_file: Option<PathBuf>,
    session: Option<SessionId>,
    project: Option<ProjectId>,
    prompt: Option<String>,
    input_id: Option<MessageId>,
    images: Vec<PathBuf>,
    files: Vec<PathBuf>,
    output_schema: Option<String>,
    /// The Session title (`--title`, run only).
    title: Option<String>,
    /// oracle-style message words (`run` only).
    message: Vec<String>,
    format: Option<String>,
    reasoning_effort: Option<String>,
    overrides: RunOverrides,
    selection: crate::StartupSelection,
    limits: RunLimits,
    worktree: Option<PathBuf>,
    preset: Option<&'static str>,
    session_mode: Option<grapt_types::SessionMode>,
    auto: AutoReply,
}
