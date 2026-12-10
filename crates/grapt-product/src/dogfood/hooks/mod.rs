//! Configured hooks share the existing command owner and durable notices.
//! V1 bindings receive metadata; v2 tool bindings additionally receive tool input.
//! Prompt, transcript, provider credentials and inherited seat identity stay absent.
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use grapt_session::inbox::InboxGateway;
use grapt_session::notice::{LifecycleHookScope, NoticeError};
use grapt_store::{OsRandomIds, SystemClock};
use grapt_types::{DeterministicAuthorities, SessionId, ToolCallId};

pub(super) mod background;
mod command;
pub(in crate::dogfood) use command::{CommandError, ConfiguredCommand};
mod config;
mod decision;
pub(in crate::dogfood) mod helper;
mod matcher;
pub(in crate::dogfood) use matcher::aliases as claude_tool_aliases;
pub(in crate::dogfood) mod plugin;
pub(in crate::dogfood) mod session_end;
mod waiting;
use decision::RefusalKind;
pub(in crate::dogfood) use decision::{HookError, HookResult, PermissionDecision};
pub(in crate::dogfood) mod plan;
use super::process_control::ShellRunError;
use super::shell_environment::{Environment, EnvironmentError};
pub(in crate::dogfood) use config::Event;
pub(in crate::dogfood) use config::{HookSettings, HookSettingsError};

const MAX_INPUT_BYTES: usize = 16 * 1024;
const MAX_STOP_REASON_BYTES: usize = 2048;
const EVENT_TIMEOUT: Duration = Duration::from_secs(60);
// Both terminal events must finish inside the runtime's 60-second shutdown
// allowance, leaving time for existing context-resource cleanup.
const TERMINAL_EVENT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub(in crate::dogfood) struct NoticeContext {
    pub gateway: InboxGateway,
    pub ids: Arc<OsRandomIds>,
    pub clock: Arc<SystemClock>,
    pub scope: LifecycleHookScope,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum HookDispatchError {
    #[error("configured hook environment is absent")]
    MissingEnvironment,
    #[error("{} hook {hook}: {source}", .event.as_str())]
    Command {
        event: Event,
        hook: grapt_types::HookId,
        #[source]
        source: HookAttemptError,
    },
    #[error("{} hook event exceeded {} ms", .event.as_str(), .deadline.as_millis())]
    Timeout {
        event: Event,
        deadline: Duration,
        #[source]
        source: tokio::time::error::Elapsed,
    },
    #[error("combined hook annotations exceed 8192 bytes")]
    AnnotationBound,
    #[error("hook result encoding failed")]
    Encode(#[source] serde_json::Error),
    #[error("{0}")]
    Gateway(#[source] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Record(#[source] NoticeError),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum HookAttemptError {
    #[error("{0}")]
    Command(#[from] HookError),
    #[error("{0}")]
    Owner(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("{0}")]
    Input(#[from] HookInputError),
    #[error("{0}")]
    Conformance(#[from] HookConformanceError),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum HookInputError {
    #[error("hook input encoding failed")]
    Encode(#[source] serde_json::Error),
    #[error("hook metadata exceeds 16384 bytes")]
    TooLarge,
}

/// A hook decision that does not fit its event or its owner's authority.
#[derive(Debug, thiserror::Error)]
pub(crate) enum HookConformanceError {
    #[error("hook output names a different lifecycle event")]
    DifferentEvent,
    #[error("PermissionRequest requires decision.behavior and cannot replace input")]
    PermissionRequestShape,
    #[error("project hook cannot replace tool input after user enforcement")]
    ProjectInputReplacement,
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum HookLoadError {
    #[error("{0}")]
    Settings(#[from] HookSettingsError),
    #[error("ephemeral runs do not support configured lifecycle hooks")]
    Ephemeral,
    #[error("{0}")]
    Environment(#[from] EnvironmentError),
}

impl HookDispatchError {
    /// Extract a bounded non-empty continuation reason from a typed `Stop`
    /// hook block/refusal (`decision: "block"` or exit 2). Tool permission
    /// denials, `continue: false` hard halts, and empty refusals return `None`.
    pub(super) fn stop_block_reason(&self) -> Option<String> {
        let Self::Command {
            event: Event::Stop,
            source: HookAttemptError::Command(HookError::Refused(refusal)),
            ..
        } = self
        else {
            return None;
        };
        match refusal.kind {
            RefusalKind::Block | RefusalKind::Exit2 => {
                refusal.reason.as_deref().map(bounded_stop_reason)
            }
            RefusalKind::PermissionDeny | RefusalKind::StopProcessing => None,
        }
    }
}

impl From<HookDispatchError> for String {
    fn from(error: HookDispatchError) -> Self {
        error.to_string()
    }
}

struct DispatchRequest<'a> {
    event: Event,
    session: &'a SessionId,
    tool: Option<(&'a str, &'a ToolCallId)>,
    payload: Option<&'a serde_json::Value>,
    alias: Option<&'a str>,
    stop_hook_active: bool,
}

#[derive(Debug, Clone)]
pub(in crate::dogfood) struct HookRuntime {
    settings: HookSettings,
    environment: Option<Environment>,
    workspace: PathBuf,
    notices: Option<NoticeContext>,
    process_owner: Option<Arc<super::process_control::ShellOwners>>,
    async_hooks: Arc<background::AsyncHookHandle>,
}
impl HookRuntime {
    pub(in crate::dogfood) fn disabled(workspace: &Path) -> Self {
        Self {
            settings: HookSettings::default(),
            environment: None,
            workspace: workspace.into(),
            notices: None,
            process_owner: None,
            async_hooks: Arc::new(background::AsyncHookHandle::default()),
        }
    }

    pub(in crate::dogfood) fn load_ephemeral(
        workspace: &Path,
        service: &Path,
    ) -> Result<Self, HookLoadError> {
        let settings = HookSettings::load(workspace, service)?;
        if Event::ALL
            .iter()
            .any(|event| !settings.commands(*event).is_empty())
        {
            return Err(HookLoadError::Ephemeral);
        }
        Ok(Self {
            settings,
            environment: None,
            workspace: workspace.into(),
            notices: None,
            process_owner: None,
            async_hooks: Arc::new(background::AsyncHookHandle::default()),
        })
    }

    pub(in crate::dogfood) fn load(
        workspace: &Path,
        service: &Path,
        credentials: &[String],
    ) -> Result<Self, HookLoadError> {
        let settings = HookSettings::load(workspace, service)?;
        let environment = if Event::ALL
            .iter()
            .any(|event| !settings.commands(*event).is_empty())
        {
            Some(Environment::for_hooks(service, workspace, credentials)?)
        } else {
            None
        };
        Ok(Self {
            settings,
            environment,
            workspace: workspace.into(),
            notices: None,
            process_owner: None,
            async_hooks: Arc::new(background::AsyncHookHandle::default()),
        })
    }
    pub(in crate::dogfood) fn with_notices(mut self, notices: NoticeContext) -> Self {
        self.notices = Some(notices);
        self
    }
    pub(in crate::dogfood) fn with_process_owner(
        mut self,
        shells: Arc<super::process_control::ShellOwners>,
    ) -> Self {
        self.process_owner = Some(shells);
        self
    }
    pub(in crate::dogfood) fn with_async_hooks(
        mut self,
        async_hooks: Arc<background::AsyncHookHandle>,
    ) -> Self {
        self.async_hooks = async_hooks;
        self
    }
    pub(in crate::dogfood) async fn fire(
        &self,
        event: Event,
        session: &SessionId,
        tool: Option<(&str, &ToolCallId)>,
    ) -> Result<Vec<String>, HookDispatchError> {
        Ok(self.dispatch(event, session, tool, None, None).await?.notes)
    }

    pub(in crate::dogfood) async fn fire_tool(
        &self,
        event: Event,
        session: &SessionId,
        tool: (&str, &ToolCallId),
        input: &serde_json::Value,
        alias: Option<&str>,
    ) -> Result<HookResult, HookDispatchError> {
        self.dispatch(event, session, Some(tool), Some(input), alias)
            .await
    }

    pub(in crate::dogfood) async fn dispatch(
        &self,
        event: Event,
        session: &SessionId,
        tool: Option<(&str, &ToolCallId)>,
        payload: Option<&serde_json::Value>,
        alias: Option<&str>,
    ) -> Result<HookResult, HookDispatchError> {
        self.dispatch_request(DispatchRequest {
            event,
            session,
            tool,
            payload,
            alias,
            stop_hook_active: false,
        })
        .await
    }

    pub(super) async fn dispatch_stop(
        &self,
        session: &SessionId,
        stop_hook_active: bool,
    ) -> Result<HookResult, HookDispatchError> {
        self.dispatch_request(DispatchRequest {
            event: Event::Stop,
            session,
            tool: None,
            payload: None,
            alias: None,
            stop_hook_active,
        })
        .await
    }

    async fn dispatch_request(
        &self,
        request: DispatchRequest<'_>,
    ) -> Result<HookResult, HookDispatchError> {
        let commands = self.settings.commands(request.event);
        let name = request.tool.map(|(name, _)| name);
        let mut sync_hooks = Vec::new();
        let mut async_hooks = Vec::new();
        for hook in commands
            .iter()
            .filter(|hook| hook.matches(name, request.alias))
        {
            if hook.async_run {
                async_hooks.push(hook);
            } else {
                sync_hooks.push(hook);
            }
        }
        if sync_hooks.is_empty() && async_hooks.is_empty() {
            return Ok(HookResult::default());
        }
        let environment = self
            .environment
            .as_ref()
            .ok_or(HookDispatchError::MissingEnvironment)?;
        let mut warnings = Vec::new();
        let result = if sync_hooks.is_empty() {
            Ok(HookResult::default())
        } else {
            self.run_sync_hooks(&request, &sync_hooks, environment, &mut warnings)
                .await
        };
        if let Ok(completed) = &result {
            if !async_hooks.is_empty() {
                self.spawn_async_hooks(
                    &request,
                    &async_hooks,
                    completed,
                    environment,
                    &mut warnings,
                );
            }
        }
        if !sync_hooks.is_empty() {
            self.record_dispatch(request.session, request.event, &result, warnings)
                .await?;
        } else {
            for warning in warnings {
                self.record(
                    request.session,
                    request.event,
                    bounded_notice(&format!("warning: {warning}")),
                )
                .await?;
            }
        }
        result
    }

    async fn run_sync_hooks(
        &self,
        request: &DispatchRequest<'_>,
        sync_hooks: &[&config::HookCommand],
        environment: &Environment,
        warnings: &mut Vec<String>,
    ) -> Result<HookResult, HookDispatchError> {
        let event = request.event;
        let deadline = if matches!(
            event,
            Event::Stop | Event::Notification | Event::SubagentStop | Event::SessionEnd
        ) {
            TERMINAL_EVENT_TIMEOUT
        } else {
            EVENT_TIMEOUT
        };
        // A failed hook stops the turn only when the user marked it required.
        // Tool-call events keep their own per-call outcome: their failure
        // refuses or annotates that one call and never fails the turn.
        let skippable = |hook: &config::HookCommand| !hook.required && !per_call(event);
        // How many matching hooks ran to completion before any event timeout.
        let finished = std::sync::atomic::AtomicUsize::new(0);
        // Hooks that complete before an event timeout keep their result.
        let mut completed = HookResult::default();
        let outcome = tokio::time::timeout(deadline, async {
            let result = &mut completed;
            let mut bytes = 0usize;
            for hook in sync_hooks {
                // Legacy bindings retain their metadata-only input contract.
                let prior = hook
                    .matcher
                    .as_ref()
                    .and(result.input.as_ref().or(request.payload));
                let output = self.run_one(request, hook, prior, environment).await;
                finished.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let output = match output {
                    Ok(output) => output,
                    Err(
                        error @ (HookAttemptError::Command(HookError::Failed(_))
                        | HookAttemptError::Owner(_)
                        | HookAttemptError::Input(_)
                        | HookAttemptError::Conformance(_)),
                    ) if skippable(hook) => {
                        warnings.push(format!(
                            "{} hook {} failed and was skipped: {error}",
                            event.as_str(),
                            hook.name.as_str()
                        ));
                        continue;
                    }
                    Err(source) => {
                        return Err(HookDispatchError::Command {
                            event,
                            hook: hook.name.clone(),
                            source,
                        });
                    }
                };
                merge(event, hook, output, result, &mut bytes)?;
            }
            Ok::<_, HookDispatchError>(())
        })
        .await;
        match outcome {
            Ok(ran) => ran.map(|()| completed),
            Err(source) => {
                let error = HookDispatchError::Timeout {
                    event,
                    deadline,
                    source,
                };
                // Only a hook that never completed can be the cause.
                let done = finished.load(std::sync::atomic::Ordering::Relaxed);
                if sync_hooks.iter().skip(done).any(|hook| !skippable(hook)) {
                    Err(error)
                } else {
                    warnings.push(format!("{error}; its unfinished hooks were skipped"));
                    Ok(completed)
                }
            }
        }
    }

    fn spawn_async_hooks(
        &self,
        request: &DispatchRequest<'_>,
        async_hooks: &[&config::HookCommand],
        completed: &HookResult,
        environment: &Environment,
        warnings: &mut Vec<String>,
    ) {
        for hook in async_hooks {
            let prior = hook
                .matcher
                .as_ref()
                .and(completed.input.as_ref().or(request.payload));
            let input = match metadata(
                request.event,
                request.session,
                &self.workspace,
                request.tool,
                prior,
                request.stop_hook_active,
            ) {
                Ok(bytes) => bytes,
                Err(error) => {
                    warnings.push(format!(
                        "{} async hook {} skipped: {error}",
                        request.event.as_str(),
                        hook.name.as_str()
                    ));
                    continue;
                }
            };
            let job = background::AsyncHookJob {
                event: request.event,
                session: request.session.clone(),
                hook: (*hook).clone(),
                environment: environment.clone(),
                input,
                notices: self.notices.clone(),
                process_owner: self.process_owner.clone(),
            };
            match self.async_hooks.spawn(job) {
                Ok(()) => {}
                Err(background::SpawnSkip::Saturated) => warnings.push(format!(
                    "{} async hook {} skipped: async hook concurrency limit ({}) reached",
                    request.event.as_str(),
                    hook.name.as_str(),
                    background::MAX_CONCURRENT_ASYNC_HOOKS
                )),
                Err(background::SpawnSkip::ShuttingDown) => warnings.push(format!(
                    "{} async hook {} skipped: hook runtime is shutting down",
                    request.event.as_str(),
                    hook.name.as_str()
                )),
                Err(background::SpawnSkip::LockPoisoned) => warnings.push(format!(
                    "{} async hook {} skipped: async hook task registry lock poisoned",
                    request.event.as_str(),
                    hook.name.as_str()
                )),
            }
        }
    }

    /// Run one matching hook on its input and check its output conforms.
    async fn run_one(
        &self,
        request: &DispatchRequest<'_>,
        hook: &config::HookCommand,
        prior: Option<&serde_json::Value>,
        environment: &Environment,
    ) -> Result<HookResult, HookAttemptError> {
        let event = request.event;
        let session = request.session;
        let input = metadata(
            event,
            session,
            &self.workspace,
            request.tool,
            prior,
            request.stop_hook_active,
        )?;
        let output = if let Some(shells) = &self.process_owner {
            let hook = hook.clone();
            let environment = environment.clone();
            shells
                .run_helper_owned(session.clone(), move |control| async move {
                    Ok::<_, Infallible>(
                        command::run_controlled(&hook, &environment, &input, Some(&control)).await,
                    )
                })
                .await
                .map_err(|error: ShellRunError<Infallible>| {
                    HookAttemptError::Owner(Box::new(error))
                })?
        } else {
            command::run(hook, environment, &input).await
        }?;
        Ok(conforms(event, hook, output)?)
    }

    /// Record the event's outcome, then each warning, as bounded notices.
    async fn record_dispatch(
        &self,
        session: &SessionId,
        event: Event,
        result: &Result<HookResult, HookDispatchError>,
        warnings: Vec<String>,
    ) -> Result<(), HookDispatchError> {
        let text = match result {
            Ok(output) => serde_json::to_string(&serde_json::json!({
                "decision": output.permission.as_str(),
                "modifiedInput":output.input.is_some(), "notes":output.notes,
            }))
            .map_err(HookDispatchError::Encode)?,
            Err(reason) => reason.to_string(),
        };
        let warnings = warnings
            .into_iter()
            .map(|warning| format!("warning: {warning}"));
        for text in std::iter::once(text).chain(warnings) {
            self.record(session, event, bounded_notice(&text)).await?;
        }
        Ok(())
    }

    pub(in crate::dogfood) async fn rejected_input(
        &self,
        session: &SessionId,
        reason: &str,
    ) -> Result<(), HookDispatchError> {
        self.record(
            session,
            Event::PreToolUse,
            bounded_notice(&format!("hook modified input rejected: {reason}")),
        )
        .await
    }
    async fn record(
        &self,
        session: &SessionId,
        event: Event,
        text: String,
    ) -> Result<(), HookDispatchError> {
        let Some(context) = &self.notices else {
            return Ok(());
        };
        record_with_context(context, session, event, text).await
    }
}

pub(super) async fn record_with_context(
    context: &NoticeContext,
    session: &SessionId,
    event: Event,
    text: String,
) -> Result<(), HookDispatchError> {
    let session = session.clone();
    let clock = Arc::clone(&context.clock);
    let ids = Arc::clone(&context.ids);
    let scope = if event == Event::SessionEnd {
        LifecycleHookScope::Session
    } else {
        context.scope.clone()
    };
    // Normal tool/permission lifecycle activity hydrates these durable receipts.
    // Ending the advisory stream here would drop its approver before authorization.
    context
        .gateway
        .exclusive(move |inbox| {
            let authorities = DeterministicAuthorities::new(&*clock, &*ids);
            match &scope {
                LifecycleHookScope::Session => {
                    grapt_session::notice::record_session_lifecycle_hook(
                        inbox.store_mut(),
                        &authorities,
                        &session,
                        event,
                        &text,
                    )
                }
                LifecycleHookScope::Execution(execution) => {
                    grapt_session::notice::record_lifecycle_hook(
                        inbox.store_mut(),
                        &authorities,
                        &session,
                        execution,
                        event,
                        &text,
                    )
                }
                LifecycleHookScope::Input(input) => {
                    grapt_session::notice::record_input_lifecycle_hook(
                        inbox.store_mut(),
                        &authorities,
                        &session,
                        input,
                        event,
                        &text,
                    )
                }
            }
            .map(|_| ())
        })
        .await
        .map_err(HookDispatchError::Gateway)?
        .map_err(HookDispatchError::Record)
}

/// Fold one hook's output into the event's result. Notes share one byte
/// budget across the event's hooks.
fn merge(
    event: Event,
    hook: &config::HookCommand,
    output: HookResult,
    result: &mut HookResult,
    bytes: &mut usize,
) -> Result<(), HookDispatchError> {
    if matches!(event, Event::PreToolUse | Event::PermissionRequest) && hook.matcher.is_some() {
        // Approval is bound to the arguments the approving hook saw.
        // A later replacement cannot carry an earlier allow to a new call.
        if output.input.is_some() && result.permission == PermissionDecision::Allow {
            result.permission = PermissionDecision::Default;
        }
        if output.permission == PermissionDecision::Ask || hook.permits_allow {
            result.permission = result.permission.max(output.permission);
        }
        if output.input.is_some() {
            result.input = output.input;
        }
    }
    for note in output.notes {
        *bytes = bytes.saturating_add(note.len());
        if *bytes > grapt_session::notice::MAX_HOOK_RESULT_BYTES / 2 {
            return Err(HookDispatchError::AnnotationBound);
        }
        result.notes.push(note);
    }
    Ok(())
}

/// Events whose outcome belongs to one tool call: a failure refuses that call
/// before its effect, or annotates it after, and the turn goes on.
fn per_call(event: Event) -> bool {
    matches!(
        event,
        Event::PreToolUse | Event::PermissionRequest | Event::PostToolUse
    )
}

/// A hook's decision must fit its event and its owner's authority; one that
/// does not is a failure of that hook, never a decision to apply.
fn conforms(
    event: Event,
    hook: &config::HookCommand,
    output: HookResult,
) -> Result<HookResult, HookConformanceError> {
    if hook.matcher.is_some()
        && output
            .event
            .as_deref()
            .is_some_and(|name| name != event.as_str())
    {
        return Err(HookConformanceError::DifferentEvent);
    }
    if event == Event::PermissionRequest
        && (output.input.is_some()
            || (output.permission != PermissionDecision::Default
                && output.event.as_deref() != Some("PermissionRequest")))
    {
        return Err(HookConformanceError::PermissionRequestShape);
    }
    if matches!(event, Event::PreToolUse | Event::PermissionRequest)
        && hook.matcher.is_some()
        && output.input.is_some()
        && !hook.permits_allow
    {
        return Err(HookConformanceError::ProjectInputReplacement);
    }
    Ok(output)
}

pub(super) fn bounded_notice(text: &str) -> String {
    const SUFFIX: &str = " [hook detail truncated]";
    let limit = grapt_session::notice::MAX_HOOK_RESULT_BYTES;
    let text = text.replace('\0', "\u{fffd}");
    if text.len() <= limit {
        return text;
    }
    let mut end = limit - SUFFIX.len();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{SUFFIX}", &text[..end])
}

fn bounded_stop_reason(text: &str) -> String {
    const SUFFIX: &str = " [truncated]";
    let text = text.replace('\0', "\u{fffd}");
    if text.len() <= MAX_STOP_REASON_BYTES {
        return text;
    }
    let mut end = MAX_STOP_REASON_BYTES - SUFFIX.len();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{SUFFIX}", &text[..end])
}

fn metadata(
    event: Event,
    session: &SessionId,
    workspace: &Path,
    tool: Option<(&str, &ToolCallId)>,
    payload: Option<&serde_json::Value>,
    stop_hook_active: bool,
) -> Result<Vec<u8>, HookInputError> {
    let mut value = serde_json::json!({"hook_event_name":event.as_str(), "session_id":session.as_str(), "cwd":workspace});
    if matches!(event, Event::Stop | Event::SubagentStop) {
        value["stop_hook_active"] = stop_hook_active.into();
    }
    if let Some((name, call)) = tool {
        value["tool_name"] = name.into();
        value["tool_use_id"] = call.as_str().into();
    }
    if let Some(payload) = payload {
        value["tool_input"] = payload.clone();
    }
    let mut bytes = serde_json::to_vec(&value).map_err(HookInputError::Encode)?;
    bytes.push(b'\n');
    if bytes.len() > MAX_INPUT_BYTES {
        return Err(HookInputError::TooLarge);
    }
    Ok(bytes)
}
