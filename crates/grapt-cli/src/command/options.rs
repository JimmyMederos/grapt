//! Option accumulation and validation shared across CLI subcommands.

use std::path::PathBuf;

use grapt_types::ProjectId;

use super::arg_bound::check_len;
use super::{
    choose_preset, AutoReply, CommandError, ConnectionChoice, Flag, OutputMode, Parsed,
    SessionSelector,
};
use crate::bounds::MAX_STDIN_RECORD_BYTES;
use crate::compatibility;

impl Parsed {
    pub(super) fn has(&self, flag: Flag) -> bool {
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
            "--tool-lens" => self.read_tool_lens(arguments, index)?,
            "--context-compiler" => self.read_context_compiler(arguments, index)?,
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
            "--background-timeout" => self.read_background_timeout(arguments, index)?,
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
        assign(&mut self.overrides.service_tier, tier, "--service-tier")
    }

    fn read_tool_lens(
        &mut self,
        arguments: &[String],
        index: &mut usize,
    ) -> Result<(), CommandError> {
        let value = string_value(arguments, index, "--tool-lens")?;
        let lens = value
            .parse::<grapt_types::tool_lens::LensSelection>()
            .map_err(|_| {
                CommandError::Selection(
                    "--tool-lens accepts auto, canonical, anthropic, google, muse, openai, or openai-shell",
                )
            })?;
        if !lens.is_available() {
            return Err(CommandError::Selection(
                "--tool-lens currently supports auto, canonical, anthropic, google, muse, openai, or openai-shell",
            ));
        }
        assign(&mut self.overrides.tool_lens, lens, "--tool-lens")
    }

    fn read_context_compiler(
        &mut self,
        arguments: &[String],
        index: &mut usize,
    ) -> Result<(), CommandError> {
        let value = string_value(arguments, index, "--context-compiler")?;
        let mode = value
            .parse::<grapt_types::request_cache::ContextCompilerMode>()
            .map_err(CommandError::ContextCompiler)?;
        assign(
            &mut self.overrides.context_compiler,
            mode,
            "--context-compiler",
        )
    }

    fn read_max_steps(
        &mut self,
        arguments: &[String],
        index: &mut usize,
    ) -> Result<(), CommandError> {
        let maximum = string_value(arguments, index, "--max-steps")?
            .parse::<std::num::NonZeroU32>()
            .map_err(|_| CommandError::MaxSteps)?;
        assign(&mut self.limits.max_steps, maximum, "--max-steps")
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
        assign(&mut self.limits.max_budget_usd, limit, "--max-budget-usd")
    }

    fn read_background_timeout(
        &mut self,
        arguments: &[String],
        index: &mut usize,
    ) -> Result<(), CommandError> {
        let raw = string_value(arguments, index, "--background-timeout")?;
        let limit =
            grapt_types::BackgroundTimeout::parse(&raw).ok_or(CommandError::BackgroundTimeout)?;
        assign(
            &mut self.limits.background_timeout,
            limit,
            "--background-timeout",
        )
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
    pub(super) fn has_run_only(&self) -> bool {
        !self.message.is_empty()
            || self.input_id.is_some()
            || !self.images.is_empty()
            || !self.files.is_empty()
            || self.output_schema.is_some()
            || self.format.is_some()
            || self.title.is_some()
            || self.has(Flag::Thinking)
            || self.reasoning_effort.is_some()
            || !self.overrides.is_empty()
            || !self.selection.is_empty()
            || !self.limits.is_empty()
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
pub(super) fn parse_options(
    arguments: &[String],
    positional: bool,
) -> Result<Parsed, CommandError> {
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

pub(super) fn connection(parsed: &Parsed) -> Result<ConnectionChoice, CommandError> {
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

pub(super) fn selector(parsed: &Parsed) -> Result<SessionSelector, CommandError> {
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

pub(super) fn output_mode(parsed: &Parsed) -> Result<OutputMode, CommandError> {
    match (parsed.has(Flag::Json), parsed.has(Flag::Jsonl)) {
        (false, false) => Ok(OutputMode::Text),
        (true, false) => Ok(OutputMode::Json),
        (false, true) => Ok(OutputMode::Jsonl),
        (true, true) => Err(CommandError::Duplicate("output mode")),
    }
}

pub(super) fn reject_non_output(parsed: &Parsed, admitted: &[&str]) -> Result<(), CommandError> {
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
pub(super) fn validate_title(raw: &str) -> Result<String, CommandError> {
    let title = raw.trim();
    let within_bound = title.chars().count() <= crate::bounds::MAX_TITLE_CHARACTERS;
    let printable = title.chars().all(|ch| !ch.is_control());
    if title.is_empty() || !within_bound || !printable {
        return Err(CommandError::Title);
    }
    Ok(title.to_owned())
}
