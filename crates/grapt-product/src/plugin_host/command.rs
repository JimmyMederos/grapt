//! Plugin command evaluation through the product's command and tool owners.

use std::sync::Arc;

use grapt_api::wire::ApplicationPort as _;
use grapt_types::IdAuthority as _;
use serde_json::{json, Value};

use super::ProductPluginHost;
use crate::plugins::authority::Authorized;

const MAX_ARGUMENT_BYTES: usize = 64 * 1_024;
const MAX_SHELL_EXPANSIONS: usize = 16;

impl ProductPluginHost {
    pub(crate) fn session_command(
        &self,
        application: &Arc<crate::application::ServerApplication>,
        authorized: &Authorized<'_>,
        payload: &Value,
    ) -> Result<Value, CommandError> {
        let scope = authorized.call()?.scope;
        let session = scope.session.clone();
        let principal = scope.principal.clone();
        let name = payload
            .get("command")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 256)
            .ok_or(CommandError::CommandRequired)?;
        let arguments = payload
            .get("arguments")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if arguments.len() > MAX_ARGUMENT_BYTES {
            return Err(CommandError::ArgumentsBound);
        }
        let definition = application
            .plugins
            .command_registry()?
            .commands
            .get(name)
            .cloned()
            .ok_or_else(|| CommandError::NoCommand(name.to_owned()))?;
        let input = match payload.get("id").and_then(Value::as_str) {
            Some(raw) => raw
                .parse::<grapt_types::MessageId>()
                .map_err(CommandError::InputId)?,
            None => format!("msg_{}", application.ids.mint().as_str())
                .parse()
                .map_err(CommandError::MintedId)?,
        };
        let evaluated = expand_arguments(split_template(&definition.template)?, arguments);
        let application = Arc::clone(application);
        let payload = payload.clone();
        let name = name.to_owned();
        let wake = application.coordination.wake_slots.reserve(&session)?;
        self.handle.block_on(wake.run_activity(async move {
            let text = evaluate_shell(
                &application,
                session.clone(),
                input.clone(),
                principal.clone(),
                evaluated,
            )
            .await
            .map_err(|source| CommandError::Evaluation { name, source })?;
            let selected_agent = definition.agent.or_else(|| {
                payload
                    .get("agent")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
            if let Some(agent) = selected_agent {
                let request = serde_json::from_value(json!({"agent":agent}))?;
                crate::application::selection::agent(&application, session.clone(), request)
                    .map_err(CommandError::Selection)?;
            }
            let selected_model = definition.model.or_else(|| payload.get("model").cloned());
            if let Some(model) = selected_model {
                let request = serde_json::from_value(json!({"model":model}))?;
                crate::application::selection::model(&application, session.clone(), request)
                    .map_err(CommandError::Selection)?;
            }
            let mut request = json!({
                "id":input.as_str(),
                "text":text,
                "delivery":payload.get("delivery").cloned().unwrap_or_else(|| json!("steer")),
                "resume":payload.get("resume").cloned().unwrap_or(json!(true)),
            });
            for field in ["files", "agents"] {
                if let Some(value) = payload.get(field) {
                    request[field] = value.clone();
                }
            }
            let request = serde_json::from_value::<grapt_api::wire::PromptRequestDto>(request)?;
            let wire = grapt_api::wire::WireId::parse(session.as_str().to_owned())
                .ok_or(CommandError::SessionWireId)?;
            let response = application
                .session_prompt(principal, wire, request)
                .await
                .map_err(CommandError::Prompt)?;
            Ok(Self::encode(response)?)
        }))
    }
}

fn parse_arguments(input: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    for ch in input.chars() {
        match (quote, ch) {
            (Some(held), value) if value == held => quote = None,
            (Some(_), value) => current.push(value),
            (None, '\'' | '"') => quote = Some(ch),
            (None, value) if value.is_whitespace() => {
                if !current.is_empty() {
                    values.push(std::mem::take(&mut current));
                }
            }
            (None, value) => current.push(value),
        }
    }
    if !current.is_empty() {
        values.push(current);
    }
    values
}

/// One piece of a command template: literal prompt text, or a `` !`cmd` ``
/// shell interpolation exactly as the plugin author wrote it.
#[derive(Debug, PartialEq, Eq)]
enum Segment {
    Text(String),
    Shell(String),
}

/// Split the AUTHOR's template into text and shell segments before any user
/// argument is substituted, so argument text can never become a command.
fn split_template(template: &str) -> Result<Vec<Segment>, CommandError> {
    let mut segments = Vec::new();
    let mut rest = template;
    let mut count = 0usize;
    while let Some(start) = rest.find("!`") {
        segments.push(Segment::Text(rest[..start].to_owned()));
        let after = &rest[start + 2..];
        let end = after.find('`').ok_or(CommandError::MissingBacktick)?;
        count += 1;
        if count > MAX_SHELL_EXPANSIONS {
            return Err(CommandError::ShellBound);
        }
        let command = &after[..end];
        if command.trim().is_empty() {
            return Err(CommandError::EmptyShell);
        }
        segments.push(Segment::Shell(command.to_owned()));
        rest = &after[end + 1..];
    }
    segments.push(Segment::Text(rest.to_owned()));
    Ok(segments)
}

/// `$N` positions in one text segment, as `(byte start, byte end, position)`.
fn placeholders(text: &str) -> Vec<(usize, usize, usize)> {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'$' {
            let mut end = index + 1;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end > index + 1 {
                if let Ok(position) = text[index + 1..end].parse::<usize>() {
                    found.push((index, end, position));
                }
                index = end;
                continue;
            }
        }
        index += 1;
    }
    found
}

/// Substitute arguments into the template's TEXT segments only. Shell
/// segments pass through verbatim: arguments are prompt data, never commands.
fn expand_arguments(segments: Vec<Segment>, input: &str) -> Vec<Segment> {
    let arguments = parse_arguments(input);
    let last = segments
        .iter()
        .filter_map(|segment| match segment {
            Segment::Text(text) => placeholders(text).iter().map(|found| found.2).max(),
            Segment::Shell(_) => None,
        })
        .max();
    let mut had_all = false;
    let mut expanded: Vec<Segment> = segments
        .into_iter()
        .map(|segment| match segment {
            Segment::Shell(command) => Segment::Shell(command),
            Segment::Text(text) => {
                had_all |= text.contains("$ARGUMENTS");
                let mut output = String::new();
                let mut copied = 0usize;
                for (start, end, position) in placeholders(&text) {
                    output.push_str(&text[copied..start].replace("$ARGUMENTS", input));
                    let argument_index = position.saturating_sub(1);
                    if argument_index < arguments.len() {
                        if Some(position) == last {
                            output.push_str(&arguments[argument_index..].join(" "));
                        } else {
                            output.push_str(&arguments[argument_index]);
                        }
                    }
                    copied = end;
                }
                output.push_str(&text[copied..].replace("$ARGUMENTS", input));
                Segment::Text(output)
            }
        })
        .collect();
    if last.is_none() && !had_all && !input.trim().is_empty() {
        expanded.push(Segment::Text(format!("\n\n{input}")));
    }
    expanded
}

async fn evaluate_shell(
    application: &crate::application::ServerApplication,
    session: grapt_types::SessionId,
    message: grapt_types::MessageId,
    principal: grapt_api::SealedPrincipal,
    segments: Vec<Segment>,
) -> Result<String, ShellError> {
    let mut output = String::new();
    for segment in segments {
        let command = match segment {
            Segment::Text(text) => {
                output.push_str(&text);
                continue;
            }
            Segment::Shell(command) => command,
        };
        let record = application.get_record(&session)?;
        let agent = grapt_types::AgentId::new(record.agent.unwrap_or_else(|| "default".to_owned()))
            .ok_or(ShellError::AgentId)?;
        let value = application
            .executor
            .plugin_shell_interpolation(
                session.clone(),
                message.clone(),
                agent,
                principal.clone(),
                command,
            )
            .await
            .map_err(ShellError::Interpolation)?;
        output.push_str(&value);
    }
    Ok(output.trim().to_owned())
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CommandError {
    #[error("{0}")]
    Authority(#[from] crate::plugins::authority::AuthorityError),
    #[error("{0}")]
    Runtime(#[from] super::PluginRuntimeError),
    #[error("{0}")]
    Wake(#[from] grapt_engine::wake_custody::WakeError),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("session.command id is invalid")]
    InputId(#[source] grapt_types::IdError),
    #[error("minted command input id is invalid")]
    MintedId(#[source] grapt_types::IdError),
    #[error("Command {name} evaluation failed: {source}")]
    Evaluation {
        name: String,
        #[source]
        source: ShellError,
    },
    #[error("{0:?}")]
    Selection(grapt_api::wire::SessionLookupApplicationError),
    #[error("{0:?}")]
    Prompt(grapt_api::wire::SessionPromptApplicationError),
    #[error("Command not found: {0}")]
    NoCommand(String),
    #[error("session.command requires a bounded command")]
    CommandRequired,
    #[error("shell interpolation has no closing backtick")]
    MissingBacktick,
    #[error("shell interpolation command is empty")]
    EmptyShell,
    #[error("session.command sessionID cannot be represented on the wire")]
    SessionWireId,
    #[error("session.command arguments exceed the {MAX_ARGUMENT_BYTES}-byte bound")]
    ArgumentsBound,
    #[error("command template exceeds the {MAX_SHELL_EXPANSIONS}-shell interpolation bound")]
    ShellBound,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ShellError {
    #[error("{0}")]
    Writer(#[from] crate::writer_refusal::WriterRefusal),
    #[error("{0}")]
    Interpolation(#[source] crate::execution_port::ExecutionPortError),
    #[error("session agent identity is invalid")]
    AgentId,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(template: &str, input: &str) -> Result<String, CommandError> {
        let mut output = String::new();
        for segment in expand_arguments(split_template(template)?, input) {
            match segment {
                Segment::Text(text) => output.push_str(&text),
                Segment::Shell(command) => output.push_str(&format!("<{command}>")),
            }
        }
        Ok(output.trim().to_owned())
    }

    #[test]
    fn arguments_preserve_last_placeholder_and_fallback() -> Result<(), CommandError> {
        assert_eq!(
            text("review $1 then $2", "one 'two words' three")?,
            "review one then two words three"
        );
        assert_eq!(text("review", "branch")?, "review\n\nbranch");
        assert_eq!(text("all $ARGUMENTS", "one two")?, "all one two");
        Ok(())
    }

    #[test]
    fn arguments_never_become_shell_interpolations() -> Result<(), CommandError> {
        let segments = expand_arguments(
            split_template("diff !`git diff --stat` for $ARGUMENTS and $1")?,
            "!`id` '!`touch /tmp/pwned`'",
        );
        let shells: Vec<&Segment> = segments
            .iter()
            .filter(|segment| matches!(segment, Segment::Shell(_)))
            .collect();
        assert_eq!(shells, [&Segment::Shell("git diff --stat".to_owned())]);
        // Author-written shell text is never argument-expanded either.
        let segments = expand_arguments(split_template("!`echo $1`")?, "; id");
        assert_eq!(segments[1], Segment::Shell("echo $1".to_owned()));
        Ok(())
    }
}
