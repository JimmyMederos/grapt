//! Session selection, cancellation, and retry boundary for noninteractive use.

use std::io::Write;

mod admission;
mod background;
mod bidi;
mod gates;
mod helpers;
mod jsonl;
mod location;
mod observe;
mod outcome;
pub use crate::failure::ExitClass;
pub use gates::{RetryGate, TerminalSettlement};
pub use outcome::{
    BackgroundReceipt, CancellationCause, CancellationOutcome, RunError, RunReceipt,
};
mod permission_stall;
mod resident;
mod session_selection;

use crate::bounds::MAX_TERMINAL_POLLS;
use grapt_api::wire::SessionMessageInfoDto;
use grapt_types::{MessageId, SessionId};
use serde::Serialize;

const TERMINAL_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
/// How long a cancelled run has to hand its output back. A run parked at an
/// await answers at once; only a stdout write that the reader is not draining
/// holds its task, and one terminal-poll interval is the run loop's own cadence.
pub const CANCELLATION_HANDOFF: std::time::Duration = TERMINAL_POLL_INTERVAL;
/// The longest a run takes to exit Remote after losing its server, while its
/// stdout and stderr accept writes: every request, the event stream included,
/// ends within one request allowance, and an idle loop issues a request within
/// one terminal-poll interval. See `docs/cli-server-loss/CONTRACT.md`.
pub const SERVER_LOSS_EXIT_BOUND: std::time::Duration =
    TERMINAL_POLL_INTERVAL.saturating_add(grapt_client::api::REQUEST_ALLOWANCE);
/// The longest a run stays alive once its service stops answering: the
/// first stalled request ends within one request allowance of one idle
/// tick, and each of the reissued durable reads ends within one request
/// allowance — the same allowance and failure count the stall policy
/// bounds itself by, so the run's bound is the policy's total time plus
/// the run loop's own tick. See `docs/cli-server-loss/CONTRACT.md`.
pub const TRANSPORT_STALL_EXIT_BOUND: std::time::Duration =
    TERMINAL_POLL_INTERVAL.saturating_add(grapt_client::api::stall::MAX_TRANSPORT_STALL_TIME);
const MAX_CANCELLATION_POLLS: u8 = 8;
const CANCELLATION_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(25);

use crate::render::{execution_failure, TextRendering};
use crate::{
    ApiClient, BoundedOutput, CursorConvergence, OutputError, OutputMode, OutputReceipt,
    SessionSelector,
};

const MAX_SSE_RECONNECTS: u8 = 8;
/// Maximum advisory SSE frames accepted without durable progress advancing.
/// Sized above a full 64K-token step plus lifecycle frames so multi-attempt
/// output-limit recovery never trips `SseEventBound` while remaining finite.
const MAX_OBSERVED_SSE_EVENTS: u32 = 262_144;
/// Strictly finite run-wide SSE frame ceiling even across durable progress.
const MAX_TOTAL_OBSERVED_SSE_EVENTS: u32 = 2_097_152;
const MAX_STRUCTURED_OUTPUT_BYTES: usize = 256 * 1024;
/// What a history walk found for a run's admitted prompt.
enum RunRows {
    /// The prompt's own rows, newest-first.
    Run(Vec<SessionMessageInfoDto>),
    /// The prompt is queued; its not-run-yet notice's words.
    Queued(String),
}

struct RunRendering {
    text: TextRendering,
    jsonl: jsonl::JsonlMessages,
}

/// The permission page a run last showed, and what it refused by itself.
#[derive(Default)]
struct PermissionWatch {
    last: Option<observe::PageDigest>,
    /// Only a live request can contribute to a timeout diagnostic.
    pending: Option<grapt_api::PermissionListResponseDto>,
    /// The first request an automatic reply rejected.
    refused: Option<String>,
}

struct RunWatch {
    rendering: RunRendering,
    convergence: CursorConvergence,
    waiting: ProgressBound,
    observed_events: u32,
    total_observed_events: u32,
    last_messages: Option<observe::PageDigest>,
    permissions: PermissionWatch,
}

impl RunWatch {
    fn new(reasoning: bool, limits: crate::CliLimits) -> Self {
        Self {
            rendering: RunRendering {
                text: TextRendering::new(reasoning),
                jsonl: Default::default(),
            },
            convergence: CursorConvergence::new(limits),
            waiting: ProgressBound::allowing(limits.values().terminal_polls),
            observed_events: 0,
            total_observed_events: 0,
            last_messages: None,
            permissions: PermissionWatch::default(),
        }
    }

    fn note_durable_progress(&mut self) {
        self.observed_events = 0;
    }

    fn count_event(&mut self) -> Result<(), RunError> {
        self.observed_events = self.observed_events.saturating_add(1);
        if self.observed_events > MAX_OBSERVED_SSE_EVENTS {
            return Err(RunError::SseEventBound {
                maximum: MAX_OBSERVED_SSE_EVENTS,
            });
        }
        self.total_observed_events = self.total_observed_events.saturating_add(1);
        if self.total_observed_events > MAX_TOTAL_OBSERVED_SSE_EVENTS {
            return Err(RunError::SseEventBound {
                maximum: MAX_TOTAL_OBSERVED_SSE_EVENTS,
            });
        }
        Ok(())
    }
}

/// History pages read back to a run's admitted prompt: 200 default pages of 50
/// rows. A turn longer than that is refused by name, never shown in part.
const MAX_ADMISSION_PAGES: u16 = 200;

/// Waiting without live output or durable progress, bounded.
///
/// An event stream ends routinely (the request allowance ends a healthy one every
/// 30 s), so neither bound counts wall time or total reconnects. Both reset when the
/// session streams output or reports that its provider is alive, or an authoritative
/// relist finds changed messages or permissions. A live command or a bounded
/// provider wait also counts unless a permission needs a reply. A server
/// that stays up without progressing is refused after `MAX_SSE_RECONNECTS`
/// consecutive reconnects or `MAX_TERMINAL_POLLS` consecutive quiet polls. A server
/// too slow or busy to be read is neither: the read itself waits. A lost server
/// never reaches either bound: its relist, activity read or resubscription fails.
#[derive(Debug)]
struct ProgressBound {
    reconnects: u8,
    quiet_polls: u32,
    max_quiet_polls: u32,
    progressed_since_reconnect: bool,
    last_provider_retry: Option<String>,
}

impl Default for ProgressBound {
    fn default() -> Self {
        Self::allowing(MAX_TERMINAL_POLLS)
    }
}

impl ProgressBound {
    fn allowing(max_quiet_polls: u32) -> Self {
        Self {
            reconnects: 0,
            quiet_polls: 0,
            max_quiet_polls,
            progressed_since_reconnect: false,
            last_provider_retry: None,
        }
    }

    fn reset_quiet_bounds(&mut self) {
        self.quiet_polls = 0;
        self.progressed_since_reconnect = true;
    }

    fn clear_retry(&mut self) {
        self.last_provider_retry = None;
    }

    /// Only new output or durable changes supersede a retry diagnosis.
    fn observe(&mut self, changed: bool) {
        if changed {
            self.clear_retry();
            self.reset_quiet_bounds();
        }
    }

    /// Replayed status can explain a stall but cannot extend either bound.
    fn note_retry(&mut self, event: &crate::AdvisoryEvent) {
        use grapt_api::wire::SessionStatusInfo;
        use serde::Deserialize;
        if event.kind() != "session.status" {
            return;
        }
        let Some(status) = event.data().get("status") else {
            return;
        };
        let Ok(SessionStatusInfo::Retry {
            message, action, ..
        }) = SessionStatusInfo::deserialize(status)
        else {
            return;
        };
        let Some(attempt) = status["attempt"].as_u64().filter(|n| *n > 0) else {
            return;
        };
        let cause = match action.as_ref().map(|a| a.reason()) {
            Some("provider_slot" | "context_preparation" | "local_capacity") => return,
            Some("rate_limited") => "The provider rate-limited the request.",
            Some("credential_refreshed") => "Provider credentials were refreshed.",
            None | Some("no_progress" | "transport" | "provider_unavailable" | "retrying") => {
                "The provider was not answering."
            }
            Some(_) => "The provider request was retried.",
        };
        let detail: String = message
            .chars()
            .filter(|c| !c.is_control())
            .take(512)
            .collect();
        let detail = detail.trim();
        if !detail.is_empty() {
            self.last_provider_retry = Some(format!(
                "{cause} The latest retry followed attempt {attempt} ({detail})."
            ));
        }
    }

    fn observe_activity(
        &mut self,
        activity: &grapt_client::api::SessionActivity,
        waits_for_reply: bool,
    ) -> bool {
        let progressing =
            !waits_for_reply && (activity.command_running || activity.provider_waiting);
        if progressing {
            self.reset_quiet_bounds();
        }
        progressing
    }

    fn timeout(&self, permissions: &PermissionWatch, session: &SessionId) -> RunError {
        let mut pending = permission_stall::pending_permission_stall(&permissions.pending, session);
        if pending.is_empty() {
            if let Some(retry) = &self.last_provider_retry {
                pending = format!(". {retry}");
            }
        }
        RunError::TerminalTimeout {
            maximum: self.max_quiet_polls,
            pending,
        }
    }

    fn reconnect(&mut self) -> Result<(), RunError> {
        if std::mem::take(&mut self.progressed_since_reconnect) {
            self.reconnects = 0;
        }
        self.reconnects = self.reconnects.saturating_add(1);
        if self.reconnects > MAX_SSE_RECONNECTS {
            return Err(RunError::SseReconnectBound {
                maximum: MAX_SSE_RECONNECTS,
            });
        }
        Ok(())
    }

    fn quiet_poll_exhausted(&mut self) -> bool {
        self.quiet_polls = self.quiet_polls.saturating_add(1);
        self.quiet_polls >= self.max_quiet_polls
    }
}

#[derive(Clone)]
pub struct Runner {
    client: ApiClient,
    input_id: Option<MessageId>,
    reasoning: bool,
    reasoning_effort: Option<String>,
    selection: crate::StartupSelection,
    max_steps: Option<std::num::NonZeroU32>,
    max_budget_usd: Option<grapt_types::UsdLimit>,
    background_timeout: Option<grapt_types::BackgroundTimeout>,
    fork: bool,
    worktree: Option<std::path::PathBuf>,
    preset: Option<&'static str>,
    session_mode: Option<grapt_types::SessionMode>,
    auto: crate::AutoReply,
    resident: bool,
    title: Option<String>,
    images: Vec<grapt_api::wire::PromptInputFileAttachmentDto>,
    output_schema: Option<std::sync::Arc<grapt_schema::JsonSchema>>,
}
impl std::fmt::Debug for Runner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runner")
            .field("images", &self.images.len())
            .finish_non_exhaustive()
    }
}

impl Runner {
    pub fn new(client: ApiClient) -> Self {
        Self {
            client,
            input_id: None,
            reasoning: false,
            reasoning_effort: None,
            selection: crate::StartupSelection::default(),
            max_steps: None,
            max_budget_usd: None,
            background_timeout: None,
            fork: false,
            worktree: None,
            preset: None,
            session_mode: None,
            auto: crate::AutoReply::Off,
            resident: false,
            title: None,
            images: Vec::new(),
            output_schema: None,
        }
    }

    pub fn with_images(
        mut self,
        images: Vec<grapt_api::wire::PromptInputFileAttachmentDto>,
    ) -> Self {
        self.images = images;
        self
    }

    pub(crate) fn with_output_schema(mut self, schema: Option<grapt_schema::JsonSchema>) -> Self {
        self.output_schema = schema.map(std::sync::Arc::new);
        self
    }

    /// Choose a model and/or agent for a new Session, without changing defaults.
    pub fn with_selection(mut self, selection: crate::StartupSelection) -> Self {
        self.selection = selection;
        self
    }

    /// Select one offered effort together with the session's model before admission.
    pub fn with_reasoning_effort(mut self, effort: Option<String>) -> Self {
        self.reasoning_effort = effort;
        self
    }

    /// Runs the Session at this permission preset (`--inspect`, `--author`,
    /// `--maintainer`).
    pub fn with_preset(mut self, preset: Option<&'static str>) -> Self {
        self.preset = preset;
        self
    }

    /// Answers the turn's permission requests (`--auto`, `--yolo`,
    /// `--dangerously-skip-permissions`).
    pub fn with_auto(mut self, auto: crate::AutoReply) -> Self {
        self.auto = auto;
        self
    }

    /// Also renders reasoning (`Thinking: ...`) in a text-mode run.
    pub fn with_reasoning(mut self, reasoning: bool) -> Self {
        self.reasoning = reasoning;
        self
    }

    /// Keep the headless client attached after its initial prompt settles.
    pub fn with_resident(mut self, resident: bool) -> Self {
        self.resident = resident;
        self
    }

    /// Names the Session the run targets (`--title`) before the prompt.
    pub fn with_title(mut self, title: Option<String>) -> Self {
        self.title = title;
        self
    }

    /// Forks the selected Session and runs in the child (`--fork`).
    pub fn with_fork(mut self, fork: bool) -> Self {
        self.fork = fork;
        self
    }

    /// Creates a detached checkout for a new local Session.
    pub fn with_worktree(mut self, destination: Option<std::path::PathBuf>) -> Self {
        self.worktree = destination;
        self
    }

    /// A runner for a task of its own; an embedded child stays owned by `self`.
    /// The task watches the run, so a service that is only slow or busy does not
    /// end it, while `self` keeps short budgets for a cancellation.
    pub(crate) fn for_task(&self) -> Self {
        Self {
            client: self.client.without_child_ownership().observing(),
            input_id: self.input_id.clone(),
            reasoning: self.reasoning,
            reasoning_effort: self.reasoning_effort.clone(),
            selection: self.selection.clone(),
            max_steps: self.max_steps,
            max_budget_usd: self.max_budget_usd,
            background_timeout: self.background_timeout,
            fork: self.fork,
            worktree: self.worktree.clone(),
            preset: self.preset,
            session_mode: self.session_mode,
            auto: self.auto,
            resident: self.resident,
            title: self.title.clone(),
            images: self.images.clone(),
            output_schema: self.output_schema.clone(),
        }
    }

    pub async fn attach<O: Write, E: Write>(
        &self,
        selector: SessionSelector,
        output: &mut BoundedOutput<O, E>,
    ) -> Result<RunReceipt, RunError> {
        let (session, attempts) = self.select(selector, output.receipt()).await?;
        let response = self.client.session(&session).await?;
        emit(output, &response, &format!("attached {session}"))?;
        Ok(RunReceipt {
            schema: "grapt.cli.run-receipt.v1",
            session,
            prompted: false,
            cancelled: None,
            cancellation_outcome: None,
            exit: ExitClass::Success,
            pre_visible_attempts: attempts,
        })
    }

    pub async fn run_prompt<O: Write, E: Write>(
        &self,
        selector: SessionSelector,
        prompt: String,
        output: &mut BoundedOutput<O, E>,
    ) -> Result<RunReceipt, RunError> {
        let (session, attempts) = self.select_for_run(selector, output.receipt()).await?;
        self.run_selected(session, attempts, prompt, output).await
    }

    pub(crate) async fn run_bidi_selected<O: Write, E: Write>(
        &self,
        session: SessionId,
        output: &mut BoundedOutput<O, E>,
    ) -> Result<(), RunError> {
        bidi::run_selected(self, session, output).await
    }

    pub async fn run_selected<O: Write, E: Write>(
        &self,
        session: SessionId,
        attempts: u32,
        prompt: String,
        output: &mut BoundedOutput<O, E>,
    ) -> Result<RunReceipt, RunError> {
        output.retain_on_stdout_disconnect(self.resident);
        // Subscribe before the non-idempotent admission so the advisory stream
        // cannot create a prompt-to-subscribe miss window.
        let mut events = self
            .client
            .events_with_auto_reply((self.auto != crate::AutoReply::Off).then_some(&session))
            .await?;
        let accepted = self.admit_prompt(&session, prompt).await?;
        progress(output, &accepted, &format!("prompt accepted for {session}"))?;
        // Admitted but blocked before its turn began: the acceptance says
        // why, whether or not the durable notice could be written.
        if let Some(queued) = accepted.queued().as_present() {
            return Err(RunError::NotRunYet(format!(
                "Not run yet: {}. Your message is queued and runs on the next turn once this is fixed.",
                queued.reason().get().as_str()
            )));
        }
        let admitted = accepted.data().get().id().get().as_inner().to_string();
        let mut watch = RunWatch::new(self.reasoning, self.client.limits());
        watch
            .rendering
            .jsonl
            .begin(accepted.data().get().time_created().get().as_f64());
        self.wait_for_terminal(&session, &admitted, &mut events, &mut watch, output)
            .await?;
        let (_, run) = self
            .emit_changed_messages(
                &session,
                &admitted,
                &mut watch.last_messages,
                &mut watch.rendering,
                output,
                true,
            )
            .await?;
        let run = if self.output_schema.is_some() || self.max_budget_usd.is_some() {
            // A later admitted user input owns its own answer, even if it
            // settles before the watcher can read this turn's durable rows.
            run.rsplit(|row| matches!(row, SessionMessageInfoDto::User(_)))
                .next()
                .unwrap_or_default()
        } else {
            &run
        };
        if let Some(failure) = execution_failure(run) {
            return Err(RunError::from_execution(failure));
        }
        if let Some(schema) = &self.output_schema {
            let answer =
                crate::render::final_answer(run).ok_or(RunError::MissingStructuredOutput)?;
            let value = schema
                .validate(answer.as_bytes(), MAX_STRUCTURED_OUTPUT_BYTES)
                .map_err(RunError::OutputSchema)?;
            output.text(&value.to_string())?;
        }
        // A resident run goes on, so nothing it refused is its outcome yet.
        let refused = watch.permissions.refused.take_if(|_| !self.resident);
        let receipt = RunReceipt {
            schema: "grapt.cli.run-receipt.v1",
            session,
            prompted: true,
            cancelled: None,
            cancellation_outcome: None,
            exit: match refused {
                Some(_) => ExitClass::Refused,
                None => ExitClass::Success,
            },
            pre_visible_attempts: attempts,
        };
        if let Some(refused) = refused {
            // The turn did end, so its stream still closes with the receipt.
            if output.mode() == OutputMode::Jsonl {
                output.machine(&receipt)?;
            }
            return Err(RunError::PermissionRefused(refused));
        }
        if self.resident {
            // The Session's approver attachment must outlive this prompt.
            output.machine(&receipt)?;
            resident::follow(
                self,
                &receipt.session,
                events,
                output,
                watch.rendering.jsonl,
                watch.permissions,
            )
            .await?;
        }
        Ok(receipt)
    }

    pub async fn cancel(
        &self,
        session: SessionId,
        cause: CancellationCause,
    ) -> Result<RunReceipt, RunError> {
        if !self.client.session_active(&session).await? {
            return Ok(cancellation_receipt(
                session,
                None,
                CancellationOutcome::AlreadyTerminal,
                ExitClass::Success,
            ));
        }
        if let Err(interrupt_error) = self.client.interrupt(&session).await {
            if !self.client.session_active(&session).await? {
                return Ok(cancellation_receipt(
                    session,
                    None,
                    CancellationOutcome::AlreadyTerminal,
                    ExitClass::Success,
                ));
            }
            return Err(RunError::Api(interrupt_error));
        }
        for _poll in 0..MAX_CANCELLATION_POLLS {
            if !self.client.session_active(&session).await? {
                return Ok(cancellation_receipt(
                    session,
                    Some(cause),
                    CancellationOutcome::InterruptSettled,
                    ExitClass::Cancelled,
                ));
            }
            tokio::time::sleep(CANCELLATION_POLL_INTERVAL).await;
        }
        Err(RunError::CancellationRace)
    }

    const fn retry_gate(&self) -> RetryGate {
        RetryGate {
            maximum_attempts: crate::bounds::MAX_PRE_VISIBLE_RETRIES,
        }
    }
}

fn cancellation_receipt(
    session: SessionId,
    cancelled: Option<CancellationCause>,
    cancellation_outcome: CancellationOutcome,
    exit: ExitClass,
) -> RunReceipt {
    RunReceipt {
        schema: "grapt.cli.run-receipt.v1",
        session,
        prompted: false,
        cancelled,
        cancellation_outcome: Some(cancellation_outcome),
        exit,
        pre_visible_attempts: 1,
    }
}

/// A run's progress: machine modes emit the record, text mode keeps stdout for
/// the answer and writes the line to stderr.
fn progress<O: Write, E: Write, T: Serialize>(
    output: &mut BoundedOutput<O, E>,
    machine: &T,
    text: &str,
) -> Result<(), OutputError> {
    match output.mode() {
        OutputMode::Text => output.diagnostic(text),
        OutputMode::Json | OutputMode::Jsonl => output.machine(machine),
    }
}

fn emit<O: Write, E: Write, T: Serialize>(
    output: &mut BoundedOutput<O, E>,
    machine: &T,
    text: &str,
) -> Result<(), OutputError> {
    match output.mode() {
        OutputMode::Text => output.text(text),
        OutputMode::Json | OutputMode::Jsonl => output.machine(machine),
    }
}

/// The reply `--auto` gives a pending request for `action`: `once`, or
/// `reject` for one that would remove a file from its path, which no
/// recovery stands behind. Authority-source or unclassified requests require
/// an explicit decision under either automatic mode.
pub(crate) fn auto_reply_for(
    action: &str,
    auto: crate::AutoReply,
    metadata: Option<&serde_json::Value>,
) -> &'static str {
    let Some(policy) = metadata
        .and_then(|value| value.get("policy"))
        .and_then(serde_json::Value::as_object)
    else {
        return "reject";
    };
    // Every flag withholds approval, so one this client does not know, or
    // cannot read, does too. Only a removal can be waived.
    let waived = |flag: &str| flag == "removesFiles" && auto == crate::AutoReply::Everything;
    let classified = ["ownerFloor", "removesFiles"]
        .iter()
        .all(|flag| policy.contains_key(*flag));
    let clear = policy.iter().all(|(flag, value)| match value.as_bool() {
        Some(set) => !set || waived(flag),
        None => false,
    });
    let removes = matches!(action, "fs.delete" | "fs.move") && !waived("removesFiles");
    let lowers_containment = action.starts_with("sandbox.");
    if classified && clear && !removes && !lowers_containment {
        "once"
    } else {
        "reject"
    }
}

pub(crate) fn auto_reject_reason(
    action: &str,
    metadata: Option<&serde_json::Value>,
) -> &'static str {
    if policy_flag(metadata, "ownerFloor") {
        "credential stores and permission settings require an explicit decision"
    } else if policy_flag(metadata, "afterRejection") {
        "an earlier permission request in this turn was rejected; further mutations require explicit approval"
    } else if action.starts_with("sandbox.") {
        "lowering or expanding sandbox containment requires explicit interactive consent"
    } else {
        "automatic approval will not remove files or approve an unclassified request"
    }
}

/// Characters of a refused request's resources shown to the operator and the
/// model: a command can carry a whole file.
const MAX_REFUSED_RESOURCE_CHARS: usize = 200;

/// A refused request on one line: its action and what it asked for.
fn refused_request(action: &str, resources: &[&str]) -> String {
    let line = resources
        .join(", ")
        // Control characters could drive the operator's terminal.
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let shown = match line.char_indices().nth(MAX_REFUSED_RESOURCE_CHARS) {
        Some(_) => {
            let kept: String = line.chars().take(MAX_REFUSED_RESOURCE_CHARS - 1).collect();
            format!("{kept}\u{2026}")
        }
        None => line,
    };
    format!("{action} ({shown})")
}

/// What the operator and the model are told about a request an automatic
/// reply rejects. Nobody can be asked, so it never sends the model to a user.
/// The service rejects later changes in the turn as well, so it says that too.
fn auto_refusal(
    request: &str,
    action: &str,
    auto: crate::AutoReply,
    metadata: Option<&serde_json::Value>,
) -> String {
    let reason = auto_reject_reason(action, metadata);
    let option = match auto {
        crate::AutoReply::Everything => "--dangerously-skip-permissions",
        _ => "--auto",
    };
    format!(
        "refused {request}: {reason}. No user is present to approve it under automatic replies ({option}), so do not ask the user and do not retry. Further changes stay blocked for the rest of this turn: finish what only reads, then report what was refused."
    )
}

fn policy_flag(metadata: Option<&serde_json::Value>, flag: &str) -> bool {
    metadata
        .and_then(|value| value.get("policy"))
        .and_then(|policy| policy.get(flag))
        == Some(&serde_json::Value::Bool(true))
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
