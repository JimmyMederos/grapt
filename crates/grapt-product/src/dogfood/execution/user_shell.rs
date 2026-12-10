//! A command a person types into their Session runs once, outside any turn,
//! through the permission authority and governed shell effect provider tool
//! calls use.
use grapt_api::SealedPrincipal;
use grapt_runtime::BoundedToolInput;
use grapt_session::shell::{ShellResult, ShellStatus, MAX_OUTPUT_BYTES};
use grapt_types::{AgentId, IdAuthority, MessageId, SessionId, ToolCallId, ToolTerminalOutcome};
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
    /// Permission, plan mode, the sandbox or the effect refused; nothing ran
    /// unless the detail says it did.
    #[error("{detail}")]
    Refused {
        reason: grapt_types::ToolFailureReason,
        detail: String,
    },
    #[error("shell command result is missing")]
    Missing,
}

impl LiveExecutor {
    /// Run `command` in the Session's directory. A nonzero exit is a result,
    /// not a failure; `message` names the transcript row and permission source.
    pub(in crate::dogfood) async fn user_shell(
        &self,
        session: SessionId,
        message: MessageId,
        agent: AgentId,
        principal: SealedPrincipal,
        command: String,
    ) -> Result<ShellResult, UserShellError> {
        let record = self
            .location
            .access
            .record(&session)
            .await
            .map_err(PluginEffectError::from)?;
        let root = std::fs::canonicalize(record.placement.directory())
            .map_err(PluginEffectError::Directory)?;
        if !root.is_dir() {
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
        let output = match runner.run_user_shell(call, input).await {
            ToolTerminalOutcome::Completed { output: None } => return Ok(result(String::new())),
            ToolTerminalOutcome::Completed {
                output: Some(output),
            } => output,
            ToolTerminalOutcome::Failed { reason, detail } => {
                let detail = match detail {
                    Some(output) => self.text(&output)?,
                    None => format!("{reason:?}"),
                };
                // The shell owner's own timeout wording: the command ran.
                if let Some(at) = detail.find(TIMED_OUT) {
                    let (output, size, truncated) = tail(&detail[at..]);
                    return Ok(ShellResult {
                        status: ShellStatus::Timeout,
                        exit: None,
                        output,
                        size,
                        truncated,
                    });
                }
                return Err(UserShellError::Refused { reason, detail });
            }
            ToolTerminalOutcome::Cancelled { by } => {
                return Err(UserShellError::Refused {
                    reason: grapt_types::ToolFailureReason::EffectFailed,
                    detail: format!("shell command cancelled by {by:?}"),
                })
            }
            ToolTerminalOutcome::ResultMissing => return Err(UserShellError::Missing),
        };
        let receipt = self.text(&output)?;
        crate::dogfood::tools::sandbox::command_text(&receipt)
            .map(result)
            .map_err(UserShellError::Output)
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

const TIMED_OUT: &str = "shell timed out after ";

/// Split the shell result's closing status line from its output.
fn result(rendered: String) -> ShellResult {
    let (body, status) = rendered
        .rsplit_once("\n\n")
        .map_or(("", rendered.as_str()), |(body, last)| (body, last));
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
        None => (ShellStatus::Exited, None, rendered.as_str()),
    };
    let (output, size, truncated) = tail(body);
    ShellResult {
        status,
        exit,
        output,
        size,
        truncated,
    }
}

/// The last [`MAX_OUTPUT_BYTES`] of `body` on a character boundary, its full
/// size, and whether anything was cut.
fn tail(body: &str) -> (String, u64, bool) {
    let size = u64::try_from(body.len()).unwrap_or(u64::MAX);
    let mut start = body.len().saturating_sub(MAX_OUTPUT_BYTES);
    while !body.is_char_boundary(start) {
        start += 1;
    }
    (body[start..].to_owned(), size, start > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_closing_status_line_becomes_the_exit_and_output_keeps_its_tail() {
        let exited = result("one\ntwo\n\nCommand exited with code 3.".into());
        assert_eq!((exited.status, exited.exit), (ShellStatus::Exited, Some(3)));
        assert_eq!(
            (exited.output.as_str(), exited.truncated),
            ("one\ntwo", false)
        );
        let killed = result("partial\n\nCommand terminated by signal (signal: 9).".into());
        assert_eq!((killed.status, killed.exit), (ShellStatus::Killed, None));
        assert_eq!(result("\n\nCommand exited with code 0.".into()).output, "");
        let long = format!(
            "é{}\n\nCommand exited with code 0.",
            "x".repeat(MAX_OUTPUT_BYTES)
        );
        let cut = result(long);
        assert!(cut.truncated && cut.output.len() <= MAX_OUTPUT_BYTES);
        assert_eq!(cut.size, u64::try_from(MAX_OUTPUT_BYTES + 2).unwrap_or(0));
    }
}
