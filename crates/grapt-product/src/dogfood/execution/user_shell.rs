//! A command a person types into their Session runs once, outside any turn,
//! through the permission authority and governed shell effect provider tool
//! calls use.
use grapt_api::SealedPrincipal;
use grapt_runtime::{BoundedToolInput, ToolCancellation};
use grapt_session::shell::{ShellOutput, ShellResult, ShellStatus, MAX_OUTPUT_BYTES};
use grapt_types::{
    AgentId, IdAuthority, MessageId, SessionId, ToolCallId, ToolFailureReason, ToolTerminalOutcome,
};
use std::sync::Arc;

use super::plugin::{HookError, PluginEffectError};
use super::{registry_location, LiveExecutor, ToolRunnerContext};

/// Why a typed command did not run, or ran without a readable result.
#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum UserShellError {
    #[error("{0}")]
    Setup(#[from] PluginEffectError),
    #[error("{0}")]
    Hooks(#[from] HookError),
    #[error("shell call identity is invalid")]
    CallId,
    #[error("{0}")]
    Artifact(#[source] crate::dogfood::continuation::ArtifactReadError),
    #[error("{0}")]
    Output(#[source] crate::dogfood::tools::sandbox::CommandTextError),
    /// Permission, plan mode, the sandbox or the effect refused; nothing ran.
    #[error("{detail}")]
    Refused {
        reason: ToolFailureReason,
        detail: String,
    },
    #[error("shell command result is missing")]
    Missing,
}

/// What one typed command is: who runs it, where, and its stop signal.
pub(in crate::dogfood) struct UserShell {
    pub session: SessionId,
    pub message: MessageId,
    pub agent: AgentId,
    pub principal: SealedPrincipal,
    pub command: String,
    /// Fired to stop the command; its process group is reaped before the
    /// run returns.
    pub cancellation: ToolCancellation,
}

impl LiveExecutor {
    /// Run the command in the Session's directory. A nonzero exit, a timeout
    /// and a stop are results; only a refusal or an unreadable result is not.
    pub(in crate::dogfood) async fn user_shell(
        &self,
        shell: UserShell,
    ) -> Result<ShellResult, UserShellError> {
        let UserShell {
            session,
            message,
            agent,
            principal,
            command,
            cancellation,
        } = shell;
        let record = self
            .location
            .access
            .record(&session)
            .await
            .map_err(PluginEffectError::from)?;
        let root = tokio::fs::canonicalize(record.placement.directory())
            .await
            .map_err(PluginEffectError::Directory)?;
        if !tokio::fs::metadata(&root)
            .await
            .map_err(PluginEffectError::Directory)?
            .is_dir()
        {
            return Err(PluginEffectError::NotDirectory.into());
        }
        let hooks = self.plugin_hooks(&root, &message)?;
        let input = serde_json::to_vec(&serde_json::json!({ "command": command }))
            .map_err(PluginEffectError::from)?;
        let input = BoundedToolInput::new(input).map_err(PluginEffectError::from)?;
        let call = ToolCallId::new(format!("call_{}", self.ids.mint().as_str()))
            .ok_or(UserShellError::CallId)?;
        let policy = self.plugin_policy(&record)?;
        let credential_environment = self
            .location
            .provider_snapshot()
            .map_err(PluginEffectError::from)?
            .targets
            .0
            .credential_environment_names()
            .map(str::to_owned)
            .collect();
        let runner = self
            .location
            .permission_runner(ToolRunnerContext {
                root,
                session,
                message,
                agent,
                principal,
                project: record.project,
                location: registry_location(&record.placement),
                approval_location: record.placement,
                policy,
                credential_environment,
            })
            .with_hooks(hooks)
            .with_shadow_ledger(Arc::clone(&self.location.shadow));
        match runner.run_user_shell(call, input, cancellation).await {
            ToolTerminalOutcome::Completed { output: None } => Ok(result(String::new())),
            ToolTerminalOutcome::Completed {
                output: Some(output),
            } => {
                let receipt = self.text(&output)?;
                crate::dogfood::tools::sandbox::command_text(&receipt)
                    .map(result)
                    .map_err(UserShellError::Output)
            }
            ToolTerminalOutcome::Failed { reason, detail } => {
                let raw = match detail {
                    Some(output) => Some(self.text(&output)?),
                    None => None,
                };
                failed(reason, raw.as_deref())
            }
            ToolTerminalOutcome::Cancelled { .. } => Ok(stopped(None)),
            ToolTerminalOutcome::ResultMissing => Err(UserShellError::Missing),
        }
    }

    fn text(&self, output: &grapt_types::ToolTerminalArtifact) -> Result<String, UserShellError> {
        crate::dogfood::continuation::read_artifact_text(
            &self.location.tool_artifacts,
            output.reference(),
            output.disposition(),
            "direct shell command output",
        )
        .map(|text| text.as_str().to_owned())
        .map_err(UserShellError::Artifact)
    }
}

/// A failed run, read from its decoded execution receipt. The receipt's
/// error is the shell tool's diagnostic: `shell failed (CLASS)`, then its
/// `Cause:`, `Stderr tail:` and `Next:` sections. Only a receipt that says
/// the command ran can be a timeout or a stop; anything else is a refusal,
/// and its detail is the diagnostic, never the JSON around it.
fn failed(reason: ToolFailureReason, raw: Option<&str>) -> Result<ShellResult, UserShellError> {
    let receipt = raw.and_then(crate::dogfood::tools::sandbox::receipt);
    let error = receipt
        .as_ref()
        .and_then(|value| value.get("error"))
        .and_then(serde_json::Value::as_str);
    let ran = receipt
        .as_ref()
        .and_then(|value| value.get("ran"))
        .and_then(serde_json::Value::as_bool)
        == Some(true);
    if let (ToolFailureReason::EffectFailed, true, Some(diagnostic)) =
        (reason, ran, error.and_then(Diagnostic::parse))
    {
        match diagnostic.class {
            "timeout" => {
                return Ok(ShellResult {
                    status: ShellStatus::Timeout,
                    exit: None,
                    output: diagnostic.stderr.map(kept),
                    detail: Some(diagnostic.cause.to_owned()),
                })
            }
            "execution" if diagnostic.cause.starts_with("shell cancelled") => {
                return Ok(stopped(diagnostic.stderr.map(kept)));
            }
            _ => {}
        }
    }
    let detail = match (error, raw) {
        (Some(error), _) => error.to_owned(),
        (None, Some(raw)) => raw.to_owned(),
        (None, None) => format!("{reason:?}"),
    };
    Err(UserShellError::Refused { reason, detail })
}

/// The sections of the shell tool's failure diagnostic.
struct Diagnostic<'a> {
    class: &'a str,
    cause: &'a str,
    /// The stderr tail, when one was observed.
    stderr: Option<&'a str>,
}

impl<'a> Diagnostic<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        let (head, rest) = text.split_once("\nCause: ")?;
        let class = head.strip_prefix("shell failed (")?.strip_suffix(')')?;
        let (sections, _next) = rest.rsplit_once("\nNext: ")?;
        let (cause, stderr) = sections.split_once("\nStderr tail: ")?;
        Some(Self {
            class,
            cause,
            stderr: (stderr != "not observed").then_some(stderr),
        })
    }
}

/// A run that was stopped before it finished, with any output it captured.
pub(in crate::dogfood) fn stopped(output: Option<ShellOutput>) -> ShellResult {
    ShellResult {
        status: ShellStatus::Killed,
        exit: None,
        output,
        detail: None,
    }
}

/// The block lifecycle hooks append after a shell result.
const ANNOTATIONS: &str = "\n\n[Lifecycle hook annotations]\n";

/// Split the shell result's closing status line from its output. Hook
/// annotations follow that line; they are kept in the output but never hide
/// the status, and only a trailing block that decodes as annotations counts.
fn result(rendered: String) -> ShellResult {
    let (rendered, annotations) = match rendered.rsplit_once(ANNOTATIONS) {
        Some((before, block)) if serde_json::from_str::<Vec<String>>(block).is_ok() => {
            (before, Some(&rendered[before.len()..]))
        }
        _ => (rendered.as_str(), None),
    };
    let (body, status) = rendered
        .rsplit_once("\n\n")
        .map_or(("", rendered), |(body, last)| (body, last));
    let (status, exit, body) = match status
        .strip_prefix("Command exited with code ")
        .and_then(|code| code.strip_suffix('.'))
        .and_then(|code| code.parse::<i64>().ok())
    {
        Some(code) => (ShellStatus::Exited, Some(code), body),
        None if status.starts_with("Command terminated by signal") => {
            (ShellStatus::Killed, None, body)
        }
        // No status line: keep every byte as output.
        None => (ShellStatus::Exited, None, rendered),
    };
    let (body, notes) = supervision_notes(body);
    let body = format!("{body}{}", annotations.unwrap_or_default());
    ShellResult {
        status,
        exit,
        output: Some(kept(&body)),
        detail: notes,
    }
}

/// The shell owner's own notes, such as a host without cgroup containment,
/// trail the command's bytes as bracketed paragraphs. They are product
/// metadata, not output: they move to the detail, in order.
fn supervision_notes(body: &str) -> (&str, Option<String>) {
    let mut body = body;
    let mut notes = Vec::new();
    while let Some((before, note)) = body.rsplit_once("\n\n") {
        let supervision = (note.starts_with("[shell: ") || note.starts_with("[sandbox: "))
            && note.ends_with(']')
            && !note.contains('\n');
        if !supervision {
            break;
        }
        notes.push(note);
        body = before;
    }
    notes.reverse();
    (body, (!notes.is_empty()).then(|| notes.join("\n")))
}

/// The last [`MAX_OUTPUT_BYTES`] of `body` on a character boundary, with its
/// full size.
fn kept(body: &str) -> ShellOutput {
    let size = u64::try_from(body.len()).unwrap_or(u64::MAX);
    let mut start = body.len().saturating_sub(MAX_OUTPUT_BYTES);
    while !body.is_char_boundary(start) {
        start += 1;
    }
    ShellOutput {
        text: body[start..].to_owned(),
        size,
        truncated: start > 0,
    }
}

#[cfg(test)]
mod tests;
