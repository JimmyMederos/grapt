//! Subcommand-specific parsers built on the shared option table.

use super::arg_bound::check_len;
use super::ephemeral;
use super::{
    connection, output_mode, parse_options, reject_non_output, selector, validate_title, AutoReply,
    CliCommand, CommandError, Flag, OutputMode, Parsed, PromptSource, ServiceAction,
    SessionSelector,
};
use crate::bounds::MAX_STDIN_BYTES;
use crate::compatibility;

pub(super) fn parse_status(arguments: &[String]) -> Result<CliCommand, CommandError> {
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

pub(super) fn parse_launch(arguments: &[String]) -> Result<CliCommand, CommandError> {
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

pub(super) fn parse_attach(arguments: &[String]) -> Result<CliCommand, CommandError> {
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

pub(super) fn parse_run(arguments: &[String]) -> Result<CliCommand, CommandError> {
    let parsed = parse_options(arguments, true)?;
    if parsed.input_id.is_some() && (parsed.session.is_none() || parsed.has(Flag::Fork)) {
        return Err(CommandError::InputIdTarget);
    }
    ephemeral::validate(&parsed)?;
    if parsed.overrides.service_tier.is_some() && !parsed.has(Flag::Ephemeral) {
        return Err(CommandError::ServiceTierTarget);
    }
    if parsed.overrides.tool_lens.is_some() && !parsed.has(Flag::Ephemeral) {
        return Err(CommandError::ToolLensTarget);
    }
    if parsed.overrides.context_compiler.is_some() && !parsed.has(Flag::Embedded) {
        return Err(CommandError::ContextCompilerTarget);
    }
    if !parsed.selection.is_empty()
        && (parsed.session.is_some() || parsed.has(Flag::Resume) || parsed.has(Flag::Fork))
    {
        return Err(CommandError::SelectionTarget);
    }
    parsed
        .limits
        .validate_run(parsed.has(Flag::Background), parsed.has(Flag::Resident))?;
    if parsed.output_schema.is_some()
        && (parsed.has(Flag::Background) || parsed.has(Flag::Resident))
    {
        return Err(CommandError::OutputSchemaTarget);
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
        service_tier: parsed.overrides.service_tier,
        tool_lens: parsed.overrides.tool_lens,
        context_compiler: parsed.overrides.context_compiler,
        selection: parsed.selection.clone(),
        max_steps: parsed.limits.max_steps,
        max_budget_usd: parsed.limits.max_budget_usd,
        background_timeout: parsed.limits.background_timeout,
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
            || !parsed.limits.is_empty()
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

pub(super) fn parse_service(arguments: &[String]) -> Result<CliCommand, CommandError> {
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

pub(super) fn parse_acp(arguments: &[String]) -> Result<CliCommand, CommandError> {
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
