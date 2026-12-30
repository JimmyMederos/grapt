//! A shell command that goes on without its call: the handle the call returns,
//! and what is told of the command once it ends.
use std::sync::Arc;
use std::time::Duration;

use grapt_store::artifact::{
    ArtifactKind, ArtifactStore, CaptureBound, FilesystemArtifactStore, Sensitivity,
};
use grapt_types::{ArtifactRef, OperationId, SessionId};
use tokio::time::Instant;

use super::effects::{Live, ShellOutcome, ShellWorkFailure};
use super::redaction::{protection, redact, redact_with};
use super::sandbox::CommandEnd;
use super::shell_environment::Environment;
use super::terminal::recovery::Origin;
use crate::application::tool_seam::{ChildSeam, ProductToolPort};
use crate::background_shell::{ShellEnd, ShellExit};
use crate::background_timeout::{format_limit, BackgroundLifetime};
use crate::process_control::{Detached, ShellRunError};

/// The most of a command line its Session is reminded of.
const COMMAND_CHARS: usize = 200;
/// The most of an unobserved end's reason.
const REASON_CHARS: usize = 600;

pub(super) const UNAVAILABLE: &str = "run_in_background is not available here: only a session's own turn is woken when a command ends, not a helper agent, code or an ephemeral session. Run it in the foreground with a timeout of up to 600000 ms; no command ran";

/// The port that takes over a command a call of `session` leaves running, if
/// the Session is woken for its end.
pub(super) async fn port(
    seam: &ChildSeam,
    session: &SessionId,
) -> Option<Arc<dyn ProductToolPort>> {
    let port = seam.port()?;
    let wakes = port.wakes_for_shells(session).await;
    wakes.then(|| Arc::clone(port))
}

/// `text` on one line, at most `limit` characters. Private values are masked
/// first, `credentials` naming the configured ones: a cut or joined one would
/// no longer be recognised.
fn line(text: &str, limit: usize, credentials: &[String]) -> String {
    let safe = redact_with(text, &protection(credentials), true);
    let safe = safe.split_whitespace().collect::<Vec<_>>().join(" ");
    match safe.char_indices().nth(limit) {
        Some((end, _)) => format!("{}\u{2026}", &safe[..end]),
        None => safe,
    }
}

pub(super) fn command_line(command: &str, credentials: &[String]) -> String {
    line(command, COMMAND_CHARS, credentials)
}

/// What the call returns for a command that is still running. `waited_ms` is
/// how long the call waited, `None` for one started in the background.
/// `origin` is what a restarted service still knows of it.
pub(super) fn handle(
    (task, origin): (&OperationId, &Origin),
    live: &Live,
    waited_ms: Option<u64>,
    environment: &Environment,
    lifetime: BackgroundLifetime,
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
    let limit = format_limit(lifetime.limit_ms);
    let cap = if lifetime.headless {
        format!(
            "In this headless run it is stopped after {limit} (the headless background command time limit), or when the run is stopped."
        )
    } else {
        format!("It is stopped after {limit}, or when the user stops the session.")
    };
    let mut handle = serde_json::json!({
        "status": "running",
        "backgrounded": true,
        "task_id": task.as_str(),
        "recovery": origin,
        "output": output,
        "notice": format!(
            "{how} Continue independent work and end your turn only when blocked. \
             Completion wakes you with the exit code and output, so do not poll, sleep or start it again. \
             Verify the result before relying on it. {cap}"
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
    lifetime: BackgroundLifetime,
) -> ShellEnd {
    let result = command.ended().await;
    live.finish();
    let ran = began.elapsed();
    let line = |text: &str| line(text, REASON_CHARS, &credentials);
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
            let captured = work.and_then(ShellWorkFailure::captured);
            let stopped = work.is_some_and(ShellWorkFailure::stopped)
                || matches!(error, ShellRunError::CancelledBeforeLaunch);
            let exit = match (expired, captured) {
                (Some(_), _) => ShellExit::Expired {
                    limit_ms: lifetime.limit_ms,
                    headless: lifetime.headless,
                },
                (None, _) if stopped => ShellExit::Stopped,
                // It ended by itself; only its cleanup is in doubt.
                (None, Some((exit, ..))) => exit.clone(),
                (None, None) => ShellExit::Failed(line(&error.to_string())),
            };
            let told = expired.or(captured.map(|(_, notices, output)| (notices, output)));
            let output = told.map(|(_, output)| output);
            let output = output.map(|output| output.as_bytes().to_vec());
            let unconfirmed = match &error {
                ShellRunError::WorkAndCleanup { cleanup, .. } => {
                    Some(format!("shell: command cleanup unconfirmed: {cleanup}"))
                }
                _ => None,
            };
            let mut notices = told.map_or_else(Vec::new, |(notices, _)| notices.to_vec());
            notices.extend(unconfirmed);
            if expired.is_some() {
                let stderr = live.shown().stderr;
                notices.extend(environment.sandbox_notes(stderr.as_bytes(), CommandEnd::TimedOut));
            }
            (exit, notices, output)
        }
    };
    let notices = notices.iter().map(|notice| line(notice)).collect();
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
        notices,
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

#[cfg(test)]
mod tests;

/// Resolves when the call stops waiting for its command: once it runs, and
/// after `wait` more in the foreground.
pub(super) async fn over(live: &Live, wait: Option<Duration>) {
    live.started().await;
    if let Some(wait) = wait {
        tokio::time::sleep(wait).await;
    }
}
