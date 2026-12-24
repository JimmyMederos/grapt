//! A shell command that goes on without its call: the handle the call returns,
//! and what is told of the command once it ends.
use std::sync::Arc;
use std::time::Duration;

use grapt_store::artifact::{
    ArtifactKind, ArtifactStore, CaptureBound, FilesystemArtifactStore, Sensitivity,
};
use grapt_types::{ArtifactRef, OperationId};
use tokio::time::Instant;

use super::effects::{Live, ShellOutcome, ShellWorkFailure};
use super::redaction::{protection, redact, sanitise};
use super::sandbox::CommandEnd;
use super::shell_environment::Environment;
use crate::background_shell::{ShellEnd, ShellExit};
use crate::process_control::{Detached, ShellRunError};

/// The longest a command runs, in the foreground and background together.
const LIFETIME_MS: u64 = 7_200_000;
/// The most of a command line its Session is reminded of.
const COMMAND_CHARS: usize = 200;
/// The most of an unobserved end's reason.
const REASON_CHARS: usize = 600;

pub(super) const UNAVAILABLE: &str = "run_in_background is not available here: only a session's own turn is woken when a command ends, not a helper agent, code or an ephemeral session. Run it in the foreground with a timeout of up to 600000 ms; no command ran";

/// [`LIFETIME_MS`], which only a testkit build lets a test shorten.
pub(super) fn lifetime_ms() -> u64 {
    #[cfg(feature = "loopback-provider-testkit")]
    if let Some(shortened) = std::env::var("GRAPT_TESTKIT_SHELL_LIFETIME_MS")
        .ok()
        .and_then(|raw| raw.parse().ok())
    {
        return shortened;
    }
    LIFETIME_MS
}

/// `text` on one line, at most `limit` characters, private values masked.
fn line(text: &str, limit: usize) -> String {
    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let safe = sanitise(&words, &[]);
    match safe.char_indices().nth(limit) {
        Some((end, _)) => format!("{}\u{2026}", &safe[..end]),
        None => safe,
    }
}

pub(super) fn command_line(command: &str) -> String {
    line(command, COMMAND_CHARS)
}

/// What the call returns for a command that is still running. `waited_ms` is
/// how long the call waited, `None` for one started in the background.
pub(super) fn handle(
    task: &OperationId,
    live: &Live,
    waited_ms: Option<u64>,
    environment: &Environment,
) -> Vec<u8> {
    let shown = live.shown();
    // A command may be this slow because its sandbox lacks what it waits for.
    let notes = match waited_ms {
        Some(_) => environment.sandbox_notes(shown.stderr.as_bytes(), CommandEnd::TimedOut),
        None => Vec::new(),
    };
    let mut output = shown.stdout;
    if !shown.stderr.is_empty() {
        output.push_str(&format!("\n[stderr]\n{}", shown.stderr));
    }
    let how = match waited_ms {
        Some(waited) => format!("The command is still running after {waited} ms and was moved to the background; it was not stopped."),
        None => "The command is running in the background.".to_owned(),
    };
    let mut handle = serde_json::json!({
        "status": "running",
        "backgrounded": true,
        "task_id": task.as_str(),
        "output": output,
        "notice": format!(
            "{how} You are woken with its exit code and output when it ends, so do not poll, sleep or start it again: do what does not depend on it, then end your turn. It is stopped after {} minutes, or when the user stops the session.",
            lifetime_ms().div_ceil(60_000)
        ),
    });
    if !notes.is_empty() {
        handle["sandbox_notes"] = serde_json::json!(notes);
    }
    handle.to_string().into_bytes()
}

/// Wait for the command and describe its end.
pub(super) async fn ended(
    command: Detached<ShellOutcome, ShellWorkFailure>,
    live: Arc<Live>,
    environment: Arc<Environment>,
    began: Instant,
    credentials: Vec<String>,
    artifacts: Arc<FilesystemArtifactStore>,
) -> ShellEnd {
    let result = command.ended().await;
    let ran = began.elapsed();
    let (exit, notices, output) = match result {
        Ok(mut outcome) => {
            let exit = outcome.exit();
            let notices = std::mem::take(&mut outcome.notices);
            (exit, notices, outcome.model_output().ok())
        }
        Err(error) => {
            let work = match &error {
                ShellRunError::Work(work) | ShellRunError::WorkAndCleanup { work, .. } => {
                    Some(work)
                }
                ShellRunError::ResourceLimit
                | ShellRunError::HelperIdentityExhausted
                | ShellRunError::DuplicateOwner
                | ShellRunError::CancelledBeforeLaunch
                | ShellRunError::NoResult(_)
                | ShellRunError::Cleanup(_) => None,
            };
            let expired = work.and_then(ShellWorkFailure::timed_out);
            let stopped = work.is_some_and(ShellWorkFailure::stopped)
                || matches!(error, ShellRunError::CancelledBeforeLaunch);
            let exit = match (expired, stopped) {
                (Some(_), _) => ShellExit::Expired {
                    limit_ms: lifetime_ms(),
                },
                (None, true) => ShellExit::Stopped,
                (None, false) => ShellExit::Failed(line(&error.to_string(), REASON_CHARS)),
            };
            let output = expired.map(|output| output.as_bytes().to_vec());
            let unconfirmed = match &error {
                ShellRunError::WorkAndCleanup { cleanup, .. } => Some(format!(
                    "shell: command cleanup unconfirmed: {}",
                    line(&cleanup.to_string(), REASON_CHARS)
                )),
                _ => None,
            };
            let mut notices: Vec<_> = unconfirmed.into_iter().collect();
            if expired.is_some() {
                let stderr = live.shown().stderr;
                notices.extend(environment.sandbox_notes(stderr.as_bytes(), CommandEnd::TimedOut));
            }
            (exit, notices, output)
        }
    };
    let shown = live.shown();
    let artifact = match output.filter(|_| shown.omits) {
        Some(output) => retained(output, credentials, artifacts).await,
        None => None,
    };
    ShellEnd {
        exit,
        ran,
        stdout: shown.stdout,
        stderr: shown.stderr,
        notices: notices
            .into_iter()
            .map(|notice| line(&notice, REASON_CHARS))
            .collect(),
        artifact,
    }
}

/// Keep the longer capture, private values masked. Without it the Session
/// still has the end of both streams.
async fn retained(
    output: Vec<u8>,
    credentials: Vec<String>,
    artifacts: Arc<FilesystemArtifactStore>,
) -> Option<ArtifactRef> {
    let captured = tokio::task::spawn_blocking(move || {
        let text = String::from_utf8_lossy(&output);
        // Masking may lengthen a value; what grows past this loses its start.
        let limit = text.len().saturating_mul(2);
        let safe = redact(
            &text,
            &protection(&credentials).map(|tail| tail.keeping(limit)),
        );
        let bound = CaptureBound::new(grapt_runtime::MAX_BLOCK_CAPTURE_BYTES, 64 * 1_024)?;
        artifacts
            .capture(
                std::io::Cursor::new(safe.into_bytes()),
                bound,
                ArtifactKind::CapturedOutput,
                Sensitivity::Ordinary,
            )
            .ok()
    })
    .await;
    match captured {
        Ok(Some(captured)) => Some(captured.reference().clone()),
        Ok(None) | Err(_) => {
            grapt_extensions::server_log::warn(format_args!(
                "a background command's full output could not be kept"
            ));
            None
        }
    }
}

/// Resolves when the call stops waiting for its command: once it runs, and
/// after `wait` more in the foreground.
pub(super) async fn over(live: &Live, wait: Option<Duration>) {
    live.started().await;
    if let Some(wait) = wait {
        tokio::time::sleep(wait).await;
    }
}
