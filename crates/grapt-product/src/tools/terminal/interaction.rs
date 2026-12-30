//! Terminal command execution, stdin delivery, interrupt handling, and output observation.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use crate::tools::sandbox::CommandEnd;
use grapt_permission::command_safety::ResolvedTerminal;
use grapt_runtime::BoundedToolInput;
use grapt_tools::local::terminal::state::{CleanupState, PipeState, ShellTerminal};
use grapt_types::{OperationId, SessionId, ToolFailureReason};
use tokio::sync::oneshot;

#[cfg(windows)]
use super::windows_diagnostics;
use super::{
    arguments, process, report, supervise, CleanupFailure, Entry, ExecSpec, Input, Observation,
    StdinSpec, Supervision, TerminalAccessError, TerminalRegistry, DRAIN_GRACE,
};
use crate::tools::{
    bare_invoke_capability, lock, mcp_call, path_text, sandbox, EffectTarget, PreparedEffect,
};

/// How long a console Ctrl-C may take to end a Windows terminal command
/// before its job is terminated instead.
#[cfg(windows)]
const INTERRUPT_GRACE: Duration = Duration::from_secs(2);
const INTERRUPT_FALLBACK: &str = "Ctrl-C did not end the command within 2 seconds (an ancestor process may have disabled console Ctrl-C)";
/// Windows' exit status for a process ended by Ctrl-C, as an exit code.
pub(super) const CONTROL_C_EXIT_CODE: i32 = -1_073_741_510;

/// The result's account of a forced interrupt: that termination was
/// requested, and the exit actually observed. Which of the command, the
/// shim or an escalation produced a status is not known here, so no order
/// or cause is claimed beyond what the status itself is.
pub(super) fn interrupt_note(forced: bool, exit: Option<&ShellTerminal>) -> Option<String> {
    forced.then(|| match exit {
        None => format!("{INTERRUPT_FALLBACK}; termination of its job was requested"),
        Some(ShellTerminal::Exited(CONTROL_C_EXIT_CODE)) => format!(
            "{INTERRUPT_FALLBACK}; termination of its job was requested and it exited with the Ctrl-C exit status"
        ),
        Some(ShellTerminal::Exited(code)) => format!(
            "{INTERRUPT_FALLBACK}; termination of its job was requested and it exited with status {code}"
        ),
        Some(_) => format!(
            "{INTERRUPT_FALLBACK}; termination of its job was requested; the status reports how it ended"
        ),
    })
}

impl Entry {
    pub(super) fn acquire(self: &Arc<Self>) -> Result<Interaction, TerminalAccessError> {
        self.interaction
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| TerminalAccessError::Busy)?;
        Ok(Interaction {
            entry: Arc::clone(self),
        })
    }
}

pub(super) struct Interaction {
    entry: Arc<Entry>,
}
impl Drop for Interaction {
    fn drop(&mut self) {
        self.entry.interaction.store(false, Ordering::Release);
    }
}

/// A destructive interaction is retained only once its output artifact exists.
/// Dropping an unacknowledged input delivery stops the process: replaying it
/// could otherwise execute an uncertain write twice.
pub(in crate::tools) struct Delivery {
    entry: Arc<Entry>,
    _interaction: Interaction,
    cursor: u64,
    cancel_on_drop: bool,
}

impl Delivery {
    pub fn captured(mut self) {
        lock(&self.entry.observation).cursor = self.cursor;
        self.cancel_on_drop = false;
    }
}

impl Drop for Delivery {
    fn drop(&mut self) {
        if self.cancel_on_drop {
            self.entry.cancel();
        }
    }
}

impl TerminalRegistry {
    pub(in crate::tools) async fn prepare_stdin(
        &self,
        root: &Path,
        session: &SessionId,
        input: &BoundedToolInput,
    ) -> Result<PreparedEffect, TerminalAccessError> {
        let mut spec = arguments::decode_stdin(input)?;
        let entry = self.lookup(session, &spec.operation).await?;
        spec.shell_containment = entry.spec.environment.shell_containment();
        let (action, resource, capability) = if spec.chars.is_empty() {
            (
                "shell.poll".to_owned(),
                "session terminal output".to_owned(),
                bare_invoke_capability(),
            )
        } else {
            let (section, line) = entry.input_line(&spec.chars);
            spec.line = Some(line);
            let resolved = Arc::new(ResolvedTerminal::new(
                &entry.spec.command,
                &path_text(&entry.spec.cwd),
                None,
                &format!("stdin: {}{section}", spec.chars),
            ));
            let resource = resolved.resource().to_owned();
            spec.resolved = Some(resolved);
            (
                "shell".to_owned(),
                resource,
                arguments::process_capability(root, &entry.spec),
            )
        };
        Ok(PreparedEffect {
            target: EffectTarget::TerminalStdin(spec),
            action,
            resource,
            capability,
        })
    }

    pub(in crate::tools) async fn exec(
        &self,
        session: &SessionId,
        operation: OperationId,
        spec: ExecSpec,
    ) -> Result<(Vec<u8>, Delivery), mcp_call::EffectFailure> {
        // A cancelled wait for another terminal must leave no new admission.
        self.persist_completed().await;
        if let Some(history) = &self.history {
            history
                .record(
                    session,
                    &operation,
                    grapt_store::event::session_terminal::TerminalState::Starting,
                    None,
                )
                .await
                .map_err(|error| {
                    mcp_call::EffectFailure::from(format!(
                        "command did not start; terminal admission could not be saved: {error}"
                    ))
                })?;
        }
        let entry = match self.reserve(session.clone(), operation.clone(), spec.clone()) {
            Ok(entry) => entry,
            Err(error) => {
                if let Some(history) = &self.history {
                    history.record(session, &operation, grapt_store::event::session_terminal::TerminalState::NotStarted { reason: error.to_string() }, None)
                        .await
                        .map_err(|record| mcp_call::EffectFailure::from(format!("command did not start: {error}; its refusal could not be saved: {record}")))?;
                }
                return Err(mcp_call::EffectFailure::caused_by(error));
            }
        };
        let interaction = entry
            .acquire()
            .map_err(mcp_call::EffectFailure::caused_by)?;
        let mut delivery = Delivery {
            entry: Arc::clone(&entry),
            _interaction: interaction,
            cursor: 0,
            cancel_on_drop: true,
        };
        let spawned_entry = Arc::clone(&entry);
        // Startup settlement runs to completion even when the tool call drops.
        let started = tokio::spawn(start_and_settle(spawned_entry, spec)).await;
        match started {
            Ok(outcome) => outcome?,
            Err(error) => {
                return Err(settle_spawn_failure(
                    &entry,
                    process::SpawnFailure::uncertain(format!(
                        "terminal startup owner failed: {error}"
                    )),
                )
                .await);
            }
        }
        let (bytes, cursor) = observe(
            &entry,
            entry.spec.wait_ms,
            entry.spec.page_bytes,
            None,
            false,
        )
        .await
        .map_err(mcp_call::EffectFailure::caused_by)?;
        delivery.cursor = cursor;
        Ok((bytes, delivery))
    }

    pub(in crate::tools) fn contained_input(&self, session: &SessionId, spec: &StdinSpec) -> bool {
        !spec.chars.is_empty()
            && self
                .live_entry(session, &spec.operation)
                .is_some_and(|entry| entry.spec.environment.sandbox().is_some())
    }

    pub(in crate::tools) async fn stdin(
        &self,
        session: &SessionId,
        spec: &StdinSpec,
    ) -> Result<(Vec<u8>, Delivery), mcp_call::EffectFailure> {
        let entry = self
            .lookup(session, &spec.operation)
            .await
            .map_err(mcp_call::EffectFailure::caused_by)?;
        let interaction = entry
            .acquire()
            .map_err(mcp_call::EffectFailure::caused_by)?;
        let mut delivery = Delivery {
            entry: Arc::clone(&entry),
            _interaction: interaction,
            cursor: 0,
            cancel_on_drop: false,
        };
        // Refuse an invalid retry cursor before sending input.
        if let Some(cursor) = spec.cursor {
            let data = lock(&entry.observation);
            if cursor > data.output.total() {
                return Err(mcp_call::EffectFailure::from(format!(
                    "cursor {cursor} is past the observed output; pass the latest returned output_cursor ({}) unchanged.",
                    data.cursor
                )));
            }
        }
        if !entry.spec.tty && spec.chars == "\u{3}" {
            let control = lock(&entry.control)
                .clone()
                .ok_or_else(|| mcp_call::EffectFailure::from("terminal has no process handle"))?;
            delivery.cancel_on_drop = true;
            tokio::task::spawn_blocking(move || lock(&control).interrupt())
                .await
                .map_err(|error| {
                    mcp_call::EffectFailure::new(
                        ToolFailureReason::EffectUnknown,
                        format!("terminal interrupt delivery could not be observed: {error}"),
                    )
                })?
                .map_err(mcp_call::EffectFailure::caused_by)?;
        } else if !spec.chars.is_empty() {
            // Another write delivered since this one was decided would change
            // the line it completes.
            if spec
                .line
                .as_ref()
                .is_some_and(|line| *lock(&entry.pending_input) != line.before)
            {
                return Err(mcp_call::EffectFailure::from(
                    "terminal input changed after this write was decided; send it again".to_owned(),
                ));
            }
            let sender = lock(&entry.input).clone().ok_or_else(|| {
                mcp_call::EffectFailure::from("terminal stdin is closed".to_owned())
            })?;
            delivery.cancel_on_drop = true;
            let (reply, received) = oneshot::channel();
            let writing = async {
                sender
                    .send(Input {
                        bytes: spec.chars.as_bytes().to_vec(),
                        reply,
                    })
                    .await
                    .map_err(|_| "terminal writer stopped")?;
                received
                    .await
                    .map_err(|_| "terminal input delivery is unknown")?
                    .map_err(|_| "terminal input write failed")
            };
            let written = tokio::time::timeout(DRAIN_GRACE, writing).await;
            entry.record_input(spec.line.as_ref(), matches!(written, Ok(Ok(()))));
            match written {
                Ok(Ok(())) => (),
                _ => return Err(mcp_call::EffectFailure::new(
                    ToolFailureReason::EffectUnknown,
                    "terminal stdin delivery is uncertain; process cleanup was requested; do not replay this input".into(),
                )),
            }
            #[cfg(windows)]
            if entry.spec.tty && spec.chars.contains('\u{3}') {
                interrupt_fallback(&entry);
            }
        }
        let (bytes, cursor) = observe(
            &entry,
            spec.wait_ms,
            spec.page_bytes,
            spec.cursor,
            spec.return_on_output,
        )
        .await
        .map_err(mcp_call::EffectFailure::caused_by)?;
        delivery.cursor = cursor;
        Ok((bytes, delivery))
    }
}

/// A console Ctrl-C written to a Windows terminal never stays silently lost:
/// if the command is still running after [`INTERRUPT_GRACE`], its job is
/// terminated with the Ctrl-C status and the result says so.
#[cfg(windows)]
fn interrupt_fallback(entry: &Arc<Entry>) {
    let entry = Arc::clone(entry);
    tokio::spawn(async move {
        tokio::time::sleep(INTERRUPT_GRACE).await;
        if lock(&entry.observation).exit.is_some() {
            return;
        }
        let Some(control) = lock(&entry.control).clone() else {
            return;
        };
        let forced = lock(&control).force_interrupt();
        {
            let mut data = lock(&entry.observation);
            match forced {
                // The command exited before the fallback acted: nothing to report.
                Ok(false) => return,
                Ok(true) => data.forced_interrupt = true,
                Err(error) => {
                    data.forced_interrupt = true;
                    data.cleanup_error = Some(Arc::new(CleanupFailure::Control(error)));
                }
            }
        }
        entry.changed.notify_waiters();
    });
}

async fn start_and_settle(
    entry: Arc<Entry>,
    spec: ExecSpec,
) -> Result<(), mcp_call::EffectFailure> {
    let spawned_entry = Arc::clone(&entry);
    let result = tokio::task::spawn_blocking(move || supervise::start(spawned_entry, spec)).await;
    let result = match result {
        Ok(result) => result,
        Err(error) => Err(process::SpawnFailure::uncertain(format!(
            "terminal spawn task failed: {error}"
        ))),
    };
    if let Err(failure) = result {
        return Err(settle_spawn_failure(&entry, failure).await);
    }
    lock(&entry.observation).startup_settled = true;
    entry.changed.notify_waiters();
    Ok(())
}

pub(super) async fn settle_spawn_failure(
    entry: &Entry,
    mut failure: process::SpawnFailure,
) -> mcp_call::EffectFailure {
    #[cfg(windows)]
    if let Some(record) = &failure.diagnostic {
        windows_diagnostics::log(record);
    }
    let process_started = lock(&entry.control).is_some();
    if sandbox::receipt(&failure.detail).is_none() {
        let enforcement = if process_started {
            lock(&entry.observation).enforcement.clone()
        } else if entry.spec.environment.sandbox().is_some() {
            sandbox::degraded(failure.detail.clone())
        } else {
            entry.spec.environment.intended()
        };
        let ran = if process_started {
            Some(true)
        } else {
            (!failure.effects_uncertain).then_some(false)
        };
        failure.detail = sandbox::failure(&enforcement, &failure.detail, ran);
    }
    entry.cancel();
    let uncertain = process_started || failure.effects_uncertain;
    if !process_started {
        let mut data = lock(&entry.observation);
        if let Some(receipt) = sandbox::Receipt::parse(&failure.detail) {
            data.enforcement = receipt.enforcement;
        }
        data.exit = Some(ShellTerminal::Failed(failure.detail.clone()));
        data.supervision = if uncertain {
            Supervision::Settled
        } else {
            Supervision::NotStarted
        };
        data.pipe = PipeState::Drained;
        if !failure.cleanup_confirmed {
            data.cleanup_error = Some(Arc::new(CleanupFailure::SpawnWithoutHandles));
        } else {
            data.cleanup = CleanupState::Complete;
        }
    }
    if !process_started {
        entry.persist_end().await;
    }
    let mut receipt = sandbox::receipt(&failure.detail).unwrap_or_else(|| serde_json::json!({}));
    let mut detail = receipt
        .get("error")
        .and_then(serde_json::Value::as_str)
        .filter(|detail| !detail.trim().is_empty())
        .or_else(|| {
            receipt
                .pointer("/enforcement/reason")
                .and_then(serde_json::Value::as_str)
        })
        .unwrap_or(&failure.detail)
        .to_owned();
    if let Some(error) = &lock(&entry.observation).persistence_error {
        detail = format!("{detail}; {error}; operation {}", entry.operation.as_str());
    }
    if uncertain {
        detail.push_str("; command effects are uncertain; do not replay the command");
        if !process_started {
            receipt["ran"] = serde_json::Value::Null;
        }
    }
    receipt["error"] = serde_json::json!(detail);
    let detail = receipt.to_string();
    lock(&entry.observation).startup_settled = true;
    entry.changed.notify_waiters();
    if uncertain {
        mcp_call::EffectFailure::new(ToolFailureReason::EffectUnknown, detail)
    } else {
        mcp_call::EffectFailure::from(detail)
    }
}

/// How much of a failed command's latest output is searched for its cause.
const RECENT_OUTPUT: usize = 16 * 1024;

impl Observation {
    /// An open pipe can end in a partial UTF-8 scalar that the page holds
    /// back. Waking on its first byte would repeatedly return the same cursor.
    fn page_advances(&self, cursor: u64, bound: usize) -> bool {
        self.output.total() > cursor
            && self
                .output
                .page(cursor, bound, self.pipe.is_settled())
                .is_ok_and(|page| page.cursor > cursor)
    }

    fn settled(&self) -> bool {
        self.exit.is_some()
            && self.pipe.is_settled()
            && (self.cleanup() == CleanupState::Complete || self.observed_cleanup_error().is_some())
    }
}

/// Wait for a reportable page, keeping the cursor fixed until delivery.
async fn wait_for_page(
    entry: &Entry,
    wait_ms: u64,
    bound: usize,
    cursor: Option<u64>,
    return_on_output: bool,
) -> u64 {
    let mut deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
    let start = {
        let data = lock(&entry.observation);
        let start = cursor.unwrap_or(data.cursor);
        // A buffered page is already available for pagination or replay.
        // Only a fresh burst needs time to coalesce.
        if return_on_output && data.page_advances(start, bound) {
            return start;
        }
        start
    };
    let mut coalescing = false;
    loop {
        let changed = entry.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        {
            let data = lock(&entry.observation);
            if data.settled() {
                break;
            }
            if return_on_output && !coalescing && data.page_advances(start, bound) {
                deadline = deadline.min(tokio::time::Instant::now() + Duration::from_millis(50));
                coalescing = true;
            }
        }
        if tokio::time::Instant::now() >= deadline
            || tokio::time::timeout_at(deadline, changed).await.is_err()
        {
            break;
        }
    }
    start
}

pub(super) async fn observe(
    entry: &Entry,
    wait_ms: u64,
    bound: usize,
    cursor: Option<u64>,
    return_on_output: bool,
) -> Result<(Vec<u8>, u64), TerminalOutputError> {
    let start_cursor = wait_for_page(entry, wait_ms, bound, cursor, return_on_output).await;
    entry.persist_end().await;
    let data = lock(&entry.observation);
    let page = data
        .output
        .page(start_cursor, bound, data.pipe.is_settled())
        .map_err(TerminalOutputError::Page)?;
    let next = page.cursor;
    let end = match &data.exit {
        None | Some(ShellTerminal::Exited(0) | ShellTerminal::Cancelled) => CommandEnd::Unfailed,
        Some(ShellTerminal::Exited(_) | ShellTerminal::Failed(_)) => CommandEnd::Failed,
        Some(ShellTerminal::TimedOut) => CommandEnd::TimedOut,
    };
    let environment = &entry.spec.environment;
    let mut sandbox_notes = environment.sandbox_notes(&page.bytes, end);
    if end != CommandEnd::Unfailed && sandbox_notes.is_empty() {
        // An earlier page may have shown the cause while the command still ran.
        let start = data.output.total().saturating_sub(RECENT_OUTPUT as u64);
        let recent = data
            .output
            .page(start, RECENT_OUTPUT, true)
            .map_err(TerminalOutputError::Page)?;
        sandbox_notes = environment.sandbox_notes(&recent.bytes, end);
    }
    sandbox_notes.extend(data.process_notes.iter().cloned());
    let report = report::ProcessReport {
        sandbox_notes,
        enforcement: data.enforcement.clone(),
        operation: entry.operation.clone(),
        exit: data.exit.clone(),
        pipe: data.pipe,
        cleanup: data.cleanup(),
        cleanup_error: data
            .observed_cleanup_error()
            .as_deref()
            .map(ToString::to_string),
        interrupt: interrupt_note(data.forced_interrupt, data.exit.as_ref()),
        total_bytes: data.output.total(),
        origin: entry.spec.origin.clone(),
        page,
    };
    Ok((report.encode()?, next))
}

#[derive(Debug, thiserror::Error)]
pub(super) enum TerminalOutputError {
    #[error("{0}")]
    Page(&'static str),
    #[error("{0}")]
    Report(#[from] report::ReportError),
}
