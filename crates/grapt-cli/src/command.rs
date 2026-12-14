//! A deliberately small, closed command grammar.

mod arg_bound;
pub mod completions;
pub mod documents;
pub mod ephemeral;
pub mod help;
pub mod import;
pub mod login;
pub mod mcp;
pub mod memory;
pub mod plugin;
pub(crate) mod provision;
mod session;
pub mod terminal;

use std::path::PathBuf;

use arg_bound::check_len;

use grapt_types::service_tier::ServiceTier;
use grapt_types::{MessageId, ProjectId, SessionId};

use crate::bounds::{MAX_STDIN_BYTES, MAX_STDIN_RECORD_BYTES};
use crate::compatibility;
pub use crate::{command_error::CommandError, connection_choice::ConnectionChoice};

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
        selection: crate::StartupSelection,
        max_steps: Option<std::num::NonZeroU32>,
        max_budget_usd: Option<grapt_types::UsdLimit>,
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
            "session" if rest.first().is_some_and(|value| value == "rename") => {
                session::rename(&rest[1..])
            }
            "session" => {
                provision::ProvisionCommand::parse(&rest).map(CliCommand::SessionProvision)
            }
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
    service_tier: Option<ServiceTier>,
    selection: crate::StartupSelection,
    max_steps: Option<std::num::NonZeroU32>,
    max_budget_usd: Option<grapt_types::UsdLimit>,
    worktree: Option<PathBuf>,
    preset: Option<&'static str>,
    session_mode: Option<grapt_types::SessionMode>,
    auto: AutoReply,
}

impl Parsed {
    fn has(&self, flag: Flag) -> bool {
        self.flags.contains(&flag)
    }

    fn read_flag(&mut self, option: &str) -> Result<bool, CommandError> {
        let (flag, canonical) = match option {
            "--embedded" => (Flag::Embedded, "--embedded"),
            "--ephemeral" => (Flag::Ephemeral, "--ephemeral"),
            "--resume" | "--continue" | "-c" => (Flag::Resume, "--resume"),
            "--thinking" => (Flag::Thinking, "--thinking"),
            "--fork" => (Flag::Fork, "--fork"),
            "--background" => (Flag::Background, "--background"),
            "--new" => (Flag::NewSession, "--new"),
            "--stdin" => (Flag::Stdin, "--stdin"),
            "--json" => (Flag::Json, "--json"),
            "--jsonl" => (Flag::Jsonl, "--jsonl"),
            "--resident" => (Flag::Resident, "--resident"),
            "--bidi-stdio" => (Flag::BidiStdio, "--bidi-stdio"),
            _ => return Ok(false),
        };
        if !self.flags.insert(flag) {
            return Err(CommandError::Duplicate(canonical));
        }
        Ok(true)
    }

    fn read_option(
        &mut self,
        option: &str,
        arguments: &[String],
        index: &mut usize,
    ) -> Result<(), CommandError> {
        match option {
            "--service" => assign(
                &mut self.service_root,
                path_value(arguments, index, "--service")?,
                "--service",
            )?,
            "--product" => assign(
                &mut self.product_binary,
                path_value(arguments, index, "--product")?,
                "--product",
            )?,
            "--remote" => assign(
                &mut self.remote,
                string_value(arguments, index, "--remote")?,
                "--remote",
            )?,
            "--credential" => assign(
                &mut self.credential_file,
                path_value(arguments, index, "--credential")?,
                "--credential",
            )?,
            "--session" | "-s" => {
                let raw = string_value(arguments, index, "--session")?;
                assign(
                    &mut self.session,
                    raw.parse().map_err(|_| CommandError::InvalidSession)?,
                    "--session",
                )?;
            }
            "--project" => {
                let raw = string_value(arguments, index, "--project")?;
                assign(
                    &mut self.project,
                    ProjectId::new(raw).ok_or(CommandError::InvalidProject)?,
                    "--project",
                )?;
            }
            "--prompt" => assign(
                &mut self.prompt,
                string_value(arguments, index, "--prompt")?,
                "--prompt",
            )?,
            "--input-id" => {
                let raw = string_value(arguments, index, "--input-id")?;
                assign(
                    &mut self.input_id,
                    raw.parse().map_err(|_| CommandError::InvalidInputId)?,
                    "--input-id",
                )?;
            }
            "--image" | "-i" => self.read_attachment(arguments, index, "--image")?,
            "--file" | "-f" => self.read_attachment(arguments, index, "--file")?,
            "--output-schema" => assign(
                &mut self.output_schema,
                string_value(arguments, index, "--output-schema")?,
                "--output-schema",
            )?,
            "--title" => assign(
                &mut self.title,
                string_value(arguments, index, "--title")?,
                "--title",
            )?,
            "--format" => assign(
                &mut self.format,
                string_value(arguments, index, "--format")?,
                "--format",
            )?,
            "--service-tier" => self.read_service_tier(arguments, index)?,
            "--reasoning-effort" => assign(
                &mut self.reasoning_effort,
                string_value(arguments, index, "--reasoning-effort")?,
                "--reasoning-effort",
            )?,
            "--model" | "-m" => self
                .selection
                .set_model(&string_value(arguments, index, "--model")?)?,
            "--agent" => self
                .selection
                .set_agent(&string_value(arguments, index, "--agent")?)?,
            "--max-steps" => self.read_max_steps(arguments, index)?,
            "--max-budget-usd" => self.read_max_budget(arguments, index)?,
            "--worktree" => assign(
                &mut self.worktree,
                path_value(arguments, index, "--worktree")?,
                "--worktree",
            )?,
            _ => return self.read_permission_option(option, arguments, index),
        }
        Ok(())
    }

    fn read_permission_option(
        &mut self,
        option: &str,
        arguments: &[String],
        index: &mut usize,
    ) -> Result<(), CommandError> {
        match option {
            "--plan" => assign(
                &mut self.session_mode,
                grapt_types::SessionMode::Plan,
                "--mode",
            )?,
            "--mode" => {
                let value = string_value(arguments, index, "--mode")?;
                let mode = grapt_types::SessionMode::parse(&value)
                    .ok_or(CommandError::Selection("--mode accepts plan or implement"))?;
                assign(&mut self.session_mode, mode, "--mode")?;
            }
            "--inspect" => self.choose_preset("inspect"),
            "--author" => self.choose_preset("author"),
            "--maintainer" => self.choose_preset("maintainer"),
            "--dangerously-bypass-permissions" => self.choose_preset("bypass"),
            "--auto" | "--yolo" => self.auto = self.auto.max(AutoReply::Auto),
            "--dangerously-skip-permissions" => self.auto = AutoReply::Everything,
            _ => {
                return Err(match compatibility::flag(option) {
                    Some(refusal) => CommandError::Unsupported(refusal),
                    None => CommandError::UnknownOption(option.to_owned()),
                });
            }
        }
        Ok(())
    }

    fn read_service_tier(
        &mut self,
        arguments: &[String],
        index: &mut usize,
    ) -> Result<(), CommandError> {
        let value = string_value(arguments, index, "--service-tier")?;
        let tier = value.parse().map_err(CommandError::ServiceTier)?;
        assign(&mut self.service_tier, tier, "--service-tier")
    }

    fn read_max_steps(
        &mut self,
        arguments: &[String],
        index: &mut usize,
    ) -> Result<(), CommandError> {
        let maximum = string_value(arguments, index, "--max-steps")?
            .parse::<std::num::NonZeroU32>()
            .map_err(|_| CommandError::MaxSteps)?;
        assign(&mut self.max_steps, maximum, "--max-steps")
    }

    fn read_max_budget(
        &mut self,
        arguments: &[String],
        index: &mut usize,
    ) -> Result<(), CommandError> {
        let limit = string_value(arguments, index, "--max-budget-usd")?
            .parse()
            .ok()
            .and_then(grapt_types::UsdLimit::new)
            .ok_or(CommandError::MaxBudgetUsd)?;
        assign(&mut self.max_budget_usd, limit, "--max-budget-usd")
    }

    fn read_attachment(
        &mut self,
        arguments: &[String],
        index: &mut usize,
        option: &'static str,
    ) -> Result<(), CommandError> {
        if self.images.len() + self.files.len() >= 4 {
            return Err(CommandError::AttachmentCount);
        }
        let path = path_value(arguments, index, option)?;
        if option == "--image" {
            self.images.push(path);
        } else {
            self.files.push(path);
        }
        Ok(())
    }

    /// Options only `run` admits.
    fn has_run_only(&self) -> bool {
        !self.message.is_empty()
            || self.input_id.is_some()
            || !self.images.is_empty()
            || !self.files.is_empty()
            || self.output_schema.is_some()
            || self.format.is_some()
            || self.title.is_some()
            || self.has(Flag::Thinking)
            || self.reasoning_effort.is_some()
            || self.service_tier.is_some()
            || !self.selection.is_empty()
            || self.max_steps.is_some()
            || self.max_budget_usd.is_some()
            || self.has(Flag::Fork)
            || self.has(Flag::Ephemeral)
            || self.has(Flag::Background)
            || self.has(Flag::Resident)
            || self.has(Flag::BidiStdio)
            || self.worktree.is_some()
            || self.preset.is_some()
            || self.session_mode.is_some()
            || self.auto != AutoReply::Off
    }

    /// Several preset flags resolve to the strictest, so a careless
    /// `--inspect --maintainer` never grants more than was asked for.
    fn choose_preset(&mut self, name: &'static str) {
        choose_preset(&mut self.preset, name);
    }
}

/// Parses options. `positional` admits message words and a `--` separator,
/// which only `run` takes.
fn parse_options(arguments: &[String], positional: bool) -> Result<Parsed, CommandError> {
    let mut parsed = Parsed::default();
    let mut index = 0;
    while index < arguments.len() {
        let option = arguments[index].as_str();
        match option {
            "--" if positional => {
                parsed
                    .message
                    .extend(arguments[index + 1..].iter().cloned());
                break;
            }
            _ if parsed.read_flag(option)? => {}
            _ if positional && !option.starts_with('-') => parsed.message.push(option.to_owned()),
            _ => parsed.read_option(option, arguments, &mut index)?,
        }
        index += 1;
    }
    Ok(parsed)
}

fn parse_status(arguments: &[String]) -> Result<CliCommand, CommandError> {
    let parsed = parse_options(arguments, false)?;
    let service_root = parsed
        .service_root
        .clone()
        .ok_or(CommandError::MissingValue("--service"))?;
    reject_non_output(&parsed, &["service"])?;
    Ok(CliCommand::ServiceStatus {
        service_root,
        output: output_mode(&parsed)?,
    })
}

fn parse_launch(arguments: &[String]) -> Result<CliCommand, CommandError> {
    let parsed = parse_options(arguments, false)?;
    let service_root = parsed
        .service_root
        .clone()
        .ok_or(CommandError::MissingValue("--service"))?;
    let product_binary = parsed
        .product_binary
        .clone()
        .ok_or(CommandError::MissingValue("--product"))?;
    reject_non_output(&parsed, &["service", "product"])?;
    Ok(CliCommand::Launch {
        service_root,
        product_binary,
        output: output_mode(&parsed)?,
    })
}

fn parse_attach(arguments: &[String]) -> Result<CliCommand, CommandError> {
    let parsed = parse_options(arguments, false)?;
    if parsed.prompt.is_some() || parsed.has(Flag::Stdin) || parsed.has_run_only() {
        return Err(CommandError::UnknownOption(
            "attach-only option set".to_owned(),
        ));
    }
    Ok(CliCommand::Attach {
        connection: connection(&parsed)?,
        selector: selector(&parsed)?,
        output: output_mode(&parsed)?,
    })
}

fn parse_run(arguments: &[String]) -> Result<CliCommand, CommandError> {
    let parsed = parse_options(arguments, true)?;
    if parsed.input_id.is_some() && (parsed.session.is_none() || parsed.has(Flag::Fork)) {
        return Err(CommandError::InputIdTarget);
    }
    ephemeral::validate(&parsed)?;
    if parsed.service_tier.is_some() && !parsed.has(Flag::Ephemeral) {
        return Err(CommandError::ServiceTierTarget);
    }
    if !parsed.selection.is_empty()
        && (parsed.session.is_some() || parsed.has(Flag::Resume) || parsed.has(Flag::Fork))
    {
        return Err(CommandError::SelectionTarget);
    }
    if parsed.max_steps.is_some() && parsed.has(Flag::Resident) {
        return Err(CommandError::MaxSteps);
    }
    if parsed.output_schema.is_some()
        && (parsed.has(Flag::Background) || parsed.has(Flag::Resident))
    {
        return Err(CommandError::OutputSchemaTarget);
    }
    if parsed.max_budget_usd.is_some()
        && (parsed.has(Flag::Background) || parsed.has(Flag::Resident))
    {
        return Err(CommandError::BudgetTarget);
    }
    let prompt = parse_prompt_source(&parsed)?;
    // As the TypeScript `run` did (run.ts): a fork needs a Session to fork.
    if parsed.has(Flag::Fork) && parsed.session.is_none() && !parsed.has(Flag::Resume) {
        return Err(CommandError::ForkTarget);
    }
    if parsed.worktree.is_some()
        && (parsed.session.is_some()
            || parsed.has(Flag::Resume)
            || parsed.has(Flag::Fork)
            || parsed.remote.is_some())
    {
        return Err(CommandError::WorktreeTarget);
    }
    if parsed.has(Flag::Background) && (parsed.has(Flag::Embedded) || parsed.auto != AutoReply::Off)
    {
        return Err(CommandError::BackgroundTarget);
    }
    let output = run_output_mode(&parsed)?;
    if parsed.output_schema.is_some() && output != OutputMode::Text {
        return Err(CommandError::OutputSchemaFormat);
    }
    if parsed.has(Flag::Resident) && (output != OutputMode::Jsonl || parsed.has(Flag::Background)) {
        return Err(CommandError::ResidentOutput);
    }
    if parsed.has(Flag::BidiStdio) && output != OutputMode::Jsonl {
        return Err(CommandError::BidiStdioTarget);
    }
    let title = parsed.title.as_deref().map(validate_title).transpose()?;
    Ok(CliCommand::Run {
        connection: connection(&parsed)?,
        selector: run_selector(&parsed)?,
        prompt,
        input_id: parsed.input_id.clone(),
        images: parsed.images.clone(),
        files: parsed.files.clone(),
        output_schema: parsed.output_schema.clone(),
        title,
        output,
        reasoning: parsed.has(Flag::Thinking),
        reasoning_effort: parsed.reasoning_effort.clone(),
        service_tier: parsed.service_tier,
        selection: parsed.selection.clone(),
        max_steps: parsed.max_steps,
        max_budget_usd: parsed.max_budget_usd,
        fork: parsed.has(Flag::Fork),
        ephemeral: parsed.has(Flag::Ephemeral),
        background: parsed.has(Flag::Background),
        resident: parsed.has(Flag::Resident),
        worktree: parsed.worktree.clone(),
        preset: parsed.preset,
        session_mode: parsed.session_mode,
        auto: parsed.auto,
    })
}

fn parse_prompt_source(parsed: &Parsed) -> Result<PromptSource, CommandError> {
    if parsed.has(Flag::BidiStdio) {
        if parsed.prompt.is_some()
            || parsed.has(Flag::Stdin)
            || !parsed.message.is_empty()
            || parsed.has(Flag::Background)
            || parsed.has(Flag::Resident)
            || parsed.has(Flag::Ephemeral)
            || parsed.output_schema.is_some()
            || parsed.max_steps.is_some()
            || parsed.max_budget_usd.is_some()
            || parsed.input_id.is_some()
            || !parsed.images.is_empty()
            || !parsed.files.is_empty()
        {
            return Err(CommandError::BidiStdioTarget);
        }
        return Ok(PromptSource::BidiStdio);
    }
    let words = message(&parsed.message);
    match (
        parsed.prompt.as_ref(),
        parsed.has(Flag::Stdin),
        words.as_ref(),
    ) {
        (Some(value), false, None) | (None, false, Some(value)) => {
            check_len("--prompt", value, MAX_STDIN_BYTES)?;
            Ok(PromptSource::Argument(value.clone()))
        }
        (None, true, None) => Ok(PromptSource::Stdin),
        (None, false, None) if !parsed.images.is_empty() || !parsed.files.is_empty() => {
            Ok(PromptSource::Argument(String::new()))
        }
        _ => Err(CommandError::PromptSource),
    }
}

/// Joins message words the way the TypeScript `run` did: a word containing a
/// space is quoted, with its own quotes escaped.
fn message(words: &[String]) -> Option<String> {
    let joined = words
        .iter()
        .map(|word| {
            if word.contains(' ') {
                format!("\"{}\"", word.replace('"', "\\\""))
            } else {
                word.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    (!joined.is_empty()).then_some(joined)
}

/// A run with no selector starts a new Session, as the TypeScript `run` did.
fn run_selector(parsed: &Parsed) -> Result<SessionSelector, CommandError> {
    let selected =
        parsed.session.is_some() || parsed.has(Flag::Resume) || parsed.has(Flag::NewSession);
    if selected {
        selector(parsed)
    } else if parsed.project.is_some() {
        Err(CommandError::SessionSelector)
    } else {
        Ok(SessionSelector::New)
    }
}

fn run_output_mode(parsed: &Parsed) -> Result<OutputMode, CommandError> {
    match parsed.format.as_deref() {
        None => output_mode(parsed),
        Some("default") if !parsed.has(Flag::Json) && !parsed.has(Flag::Jsonl) => {
            Ok(OutputMode::Text)
        }
        Some("default") => Err(CommandError::Duplicate("output mode")),
        Some("json") => Err(CommandError::Unsupported(compatibility::FORMAT_JSON)),
        Some(other) => Err(CommandError::Format(other.to_owned())),
    }
}

fn parse_service(arguments: &[String]) -> Result<CliCommand, CommandError> {
    let (action, rest) = arguments
        .split_first()
        .ok_or_else(|| CommandError::UnknownCommand("service".to_owned()))?;
    let action = match action.as_str() {
        "status" => ServiceAction::Status,
        "start" => ServiceAction::Start,
        other => {
            return Err(match compatibility::command("service", Some(other)) {
                Some(refusal) => CommandError::Unsupported(refusal),
                None => CommandError::UnknownCommand(format!("service {other}")),
            });
        }
    };
    let parsed = parse_options(rest, false)?;
    let service_root = parsed
        .service_root
        .clone()
        .ok_or(CommandError::MissingValue("--service"))?;
    let product_binary = match action {
        ServiceAction::Status => {
            reject_non_output(&parsed, &["service"])?;
            None
        }
        ServiceAction::Start => {
            reject_non_output(&parsed, &["service", "product"])?;
            Some(
                parsed
                    .product_binary
                    .clone()
                    .ok_or(CommandError::MissingValue("--product"))?,
            )
        }
    };
    if parsed.has(Flag::Json) || parsed.has(Flag::Jsonl) {
        return Err(CommandError::UnknownOption(
            "service renders its URL as text".to_owned(),
        ));
    }
    Ok(CliCommand::Service {
        action,
        service_root,
        product_binary,
    })
}

fn parse_acp(arguments: &[String]) -> Result<CliCommand, CommandError> {
    let parsed = parse_options(arguments, false)?;
    if parsed.session.is_some()
        || parsed.has(Flag::Resume)
        || parsed.has(Flag::NewSession)
        || parsed.project.is_some()
        || parsed.prompt.is_some()
        || parsed.has(Flag::Stdin)
        || parsed.has(Flag::Json)
        || parsed.has(Flag::Jsonl)
        || parsed.has_run_only()
    {
        return Err(CommandError::UnknownOption(
            "option not admitted by acp".to_owned(),
        ));
    }
    Ok(CliCommand::Acp {
        connection: connection(&parsed)?,
    })
}

fn connection(parsed: &Parsed) -> Result<ConnectionChoice, CommandError> {
    if parsed.has(Flag::Embedded) {
        if parsed.remote.is_some() || parsed.credential_file.is_some() {
            return Err(CommandError::ConnectionMode);
        }
        let service_root = parsed
            .service_root
            .clone()
            .ok_or(CommandError::MissingValue("--service"))?;
        let product_binary = parsed
            .product_binary
            .clone()
            .ok_or(CommandError::MissingValue("--product"))?;
        return Ok(ConnectionChoice::Embedded {
            product_binary,
            service_root,
        });
    }
    if let Some(endpoint) = &parsed.remote {
        if parsed.service_root.is_some() || parsed.product_binary.is_some() {
            return Err(CommandError::ConnectionMode);
        }
        check_len("--remote", endpoint, MAX_STDIN_RECORD_BYTES)?;
        let credential_file = parsed
            .credential_file
            .clone()
            .ok_or(CommandError::MissingValue("--credential"))?;
        return Ok(ConnectionChoice::Remote {
            endpoint: endpoint.clone(),
            credential_file,
        });
    }
    if parsed.credential_file.is_some() {
        return Err(CommandError::ConnectionMode);
    }
    if parsed.product_binary.is_some() {
        return Err(CommandError::ConnectionMode);
    }
    Ok(parsed
        .service_root
        .clone()
        .map_or(ConnectionChoice::DefaultProfile, |service_root| {
            ConnectionChoice::Discover { service_root }
        }))
}

fn selector(parsed: &Parsed) -> Result<SessionSelector, CommandError> {
    let count = usize::from(parsed.session.is_some())
        + usize::from(parsed.has(Flag::Resume))
        + usize::from(parsed.has(Flag::NewSession));
    if count != 1 || (parsed.project.is_some() && parsed.has(Flag::NewSession)) {
        return Err(CommandError::SessionSelector);
    }
    if let Some(session) = &parsed.session {
        return Ok(SessionSelector::Id {
            session: session.clone(),
            project: parsed.project.clone(),
        });
    }
    if parsed.has(Flag::Resume) {
        return Ok(SessionSelector::ResumeLast {
            project: parsed.project.clone(),
        });
    }
    Ok(SessionSelector::New)
}

fn output_mode(parsed: &Parsed) -> Result<OutputMode, CommandError> {
    match (parsed.has(Flag::Json), parsed.has(Flag::Jsonl)) {
        (false, false) => Ok(OutputMode::Text),
        (true, false) => Ok(OutputMode::Json),
        (false, true) => Ok(OutputMode::Jsonl),
        (true, true) => Err(CommandError::Duplicate("output mode")),
    }
}

fn reject_non_output(parsed: &Parsed, admitted: &[&str]) -> Result<(), CommandError> {
    let service_ok = admitted.contains(&"service") || parsed.service_root.is_none();
    let product_ok = admitted.contains(&"product") || parsed.product_binary.is_none();
    if !service_ok
        || !product_ok
        || parsed.remote.is_some()
        || parsed.credential_file.is_some()
        || parsed.has(Flag::Embedded)
        || parsed.session.is_some()
        || parsed.has(Flag::Resume)
        || parsed.has(Flag::NewSession)
        || parsed.project.is_some()
        || parsed.prompt.is_some()
        || parsed.has(Flag::Stdin)
        || parsed.has_run_only()
    {
        return Err(CommandError::UnknownOption(
            "option not admitted by command".to_owned(),
        ));
    }
    Ok(())
}

fn string_value(
    arguments: &[String],
    index: &mut usize,
    option: &'static str,
) -> Result<String, CommandError> {
    *index = index.saturating_add(1);
    arguments
        .get(*index)
        .cloned()
        .ok_or(CommandError::MissingValue(option))
}

fn path_value(
    arguments: &[String],
    index: &mut usize,
    option: &'static str,
) -> Result<PathBuf, CommandError> {
    string_value(arguments, index, option).map(PathBuf::from)
}

fn assign<T>(slot: &mut Option<T>, value: T, name: &'static str) -> Result<(), CommandError> {
    if slot.replace(value).is_some() {
        return Err(CommandError::Duplicate(name));
    }
    Ok(())
}

/// The title rules the Session store applies, checked before any service work:
/// trimmed, nonempty, no control characters, at most
/// [`crate::bounds::MAX_TITLE_CHARACTERS`] characters.
fn validate_title(raw: &str) -> Result<String, CommandError> {
    let title = raw.trim();
    let within_bound = title.chars().count() <= crate::bounds::MAX_TITLE_CHARACTERS;
    let printable = title.chars().all(|ch| !ch.is_control());
    if title.is_empty() || !within_bound || !printable {
        return Err(CommandError::Title);
    }
    Ok(title.to_owned())
}
