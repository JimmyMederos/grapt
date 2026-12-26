//! Effect-free selection of a volatile run, before installation or profile work.
//!
//! select ephemeral persistence policy before session initialization.
//! Copyright 2025 OpenAI. License/NOTICE: licenses/openai-codex/.

use super::{CliCommand, CommandError, Flag, Parsed};

/// Called before bundled dispatch, installation preparation and Windows redirects.
/// Literal prompt/option values and words after `--` are not mode switches.
pub fn parse_early(arguments: &[String]) -> Option<Result<CliCommand, CommandError>> {
    let mut values = arguments.iter();
    while let Some(value) = values.next() {
        match value.as_str() {
            "--" => break,
            "--ephemeral" => {
                return Some(if arguments.first().is_some_and(|value| value == "run") {
                    CliCommand::parse(arguments.iter().cloned())
                } else {
                    Err(CommandError::EphemeralTarget)
                });
            }
            "--service"
            | "--product"
            | "--remote"
            | "--credential"
            | "--session"
            | "-s"
            | "--project"
            | "--prompt"
            | "--title"
            | "--format"
            | "--reasoning-effort"
            | "--service-tier"
            | "--tool-lens"
            | "--context-compiler"
            | "--mode"
            | "--model"
            | "-m"
            | "--agent"
            | "--max-steps"
            | "--max-budget-usd"
            | "--background-timeout"
            | "--worktree"
            | "--profile"
            | "--setup"
            | "--image"
            | "-i"
            | "--file"
            | "-f"
            | "--output-schema" => {
                let _value = values.next();
            }
            _ => {}
        }
    }
    None
}

pub(super) fn validate(parsed: &Parsed) -> Result<(), CommandError> {
    if parsed.has(Flag::Ephemeral)
        && (!parsed.has(Flag::Embedded)
            || parsed.remote.is_some()
            || parsed.credential_file.is_some()
            || parsed.service_root.is_none()
            || parsed.product_binary.is_none()
            || parsed.session.is_some()
            || parsed.has(Flag::Resume)
            || parsed.project.is_some()
            || parsed.has(Flag::Fork)
            || parsed.has(Flag::Background)
            || parsed.has(Flag::Resident)
            || parsed.has(Flag::BidiStdio)
            || parsed.worktree.is_some())
    {
        return Err(CommandError::EphemeralTarget);
    }
    if parsed.has(Flag::Ephemeral) && parsed.limits.background_timeout.is_some() {
        return Err(CommandError::BackgroundTimeoutTarget);
    }
    Ok(())
}
