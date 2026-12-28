//! Foreground, background, resident, and bidi prompt execution.

use std::future::Future;
use std::io::{self, Write};

use tokio::io::AsyncReadExt;

use super::{
    connect_with_compiler, connection_client, diagnostic_exit, ephemeral, inputs, output_sink,
    receipt_exit, run_error_exit, termination_signal,
};
use crate::command::{ConnectionChoice, PromptSource};
use crate::host::Host;
use crate::{
    ApiClient, BoundedOutput, CancellationCause, CliLimits, CommandFailure, ExitClass, OutputError,
    OutputMode, RunError, RunReceipt, Runner, SessionSelector, CANCELLATION_HANDOFF,
};

pub(super) struct RunMode {
    pub(super) ephemeral: bool,
    pub(super) background: bool,
    pub(super) resident: bool,
}

enum SingleShotPrompt {
    Argument(String),
    Stdin,
}

struct BidiRun {
    connection: ConnectionChoice,
    selector: SessionSelector,
    title: Option<String>,
    reasoning: bool,
    reasoning_effort: Option<String>,
    context_compiler: Option<grapt_types::request_cache::ContextCompilerMode>,
    selection: crate::StartupSelection,
    fork: bool,
    worktree: Option<std::path::PathBuf>,
    preset: Option<&'static str>,
    session_mode: Option<grapt_types::SessionMode>,
    auto: crate::command::AutoReply,
}

impl BidiRun {
    async fn execute(
        self,
        limits: CliLimits,
        host: &Host,
        mut sink: BoundedOutput<io::Stdout, io::Stderr>,
    ) -> u8 {
        let local = !matches!(self.connection, ConnectionChoice::Remote { .. });
        match connect_with_compiler(self.connection, limits, host, self.context_compiler).await {
            Ok(client) => {
                let runner = Runner::new(client)
                    .with_title(self.title)
                    .with_reasoning(self.reasoning)
                    .with_reasoning_effort(self.reasoning_effort)
                    .with_selection(self.selection)
                    .with_fork(self.fork)
                    .with_worktree(self.worktree)
                    .with_preset(self.preset)
                    .with_session_mode(self.session_mode)
                    .with_auto(self.auto);
                let autostart = local.then(crate::stateengine_runtime::Autostart::begin);
                let exit = run_bidi_foreground(runner, self.selector, sink).await;
                if let Some(autostart) = autostart {
                    autostart.finish().await;
                }
                exit
            }
            Err(error) => diagnostic_exit(&mut sink, error.exit_class(), &error),
        }
    }
}

pub(super) async fn execute_command(
    command: crate::CliCommand,
    limits: CliLimits,
    host: &Host,
) -> u8 {
    let crate::CliCommand::Run {
        connection,
        selector,
        prompt,
        input_id,
        images,
        files,
        output_schema,
        title,
        output,
        reasoning,
        reasoning_effort,
        service_tier,
        tool_lens,
        context_compiler,
        selection,
        max_steps,
        max_budget_usd,
        background_timeout,
        fork,
        ephemeral,
        background,
        resident,
        worktree,
        preset,
        session_mode,
        auto,
    } = command
    else {
        return ExitClass::Usage.code();
    };
    PromptRun {
        connection,
        selector,
        prompt,
        input_id,
        images,
        files,
        output_schema,
        title,
        output,
        reasoning,
        reasoning_effort,
        service_tier,
        tool_lens,
        context_compiler,
        selection,
        max_steps,
        max_budget_usd,
        background_timeout,
        fork,
        worktree,
        preset,
        session_mode,
        auto,
        mode: RunMode {
            ephemeral,
            background,
            resident,
        },
    }
    .execute(limits, host)
    .await
}

pub(super) struct PromptRun {
    pub(super) connection: ConnectionChoice,
    pub(super) selector: SessionSelector,
    pub(super) prompt: PromptSource,
    pub(super) input_id: Option<grapt_types::MessageId>,
    pub(super) images: Vec<std::path::PathBuf>,
    pub(super) files: Vec<std::path::PathBuf>,
    pub(super) output_schema: Option<String>,
    pub(super) title: Option<String>,
    pub(super) output: OutputMode,
    pub(super) reasoning: bool,
    pub(super) reasoning_effort: Option<String>,
    pub(super) service_tier: Option<grapt_types::service_tier::ServiceTier>,
    pub(super) tool_lens: Option<grapt_types::tool_lens::LensSelection>,
    pub(super) context_compiler: Option<grapt_types::request_cache::ContextCompilerMode>,
    pub(super) selection: crate::StartupSelection,
    pub(super) max_steps: Option<std::num::NonZeroU32>,
    pub(super) max_budget_usd: Option<grapt_types::UsdLimit>,
    pub(super) background_timeout: Option<grapt_types::BackgroundTimeout>,
    pub(super) fork: bool,
    pub(super) worktree: Option<std::path::PathBuf>,
    pub(super) preset: Option<&'static str>,
    pub(super) session_mode: Option<grapt_types::SessionMode>,
    pub(super) auto: crate::command::AutoReply,
    pub(super) mode: RunMode,
}

impl PromptRun {
    fn validate_target(&self) -> Result<(), crate::CommandError> {
        if self.output_schema.is_some() && self.output != OutputMode::Text {
            return Err(crate::CommandError::OutputSchemaFormat);
        }
        if self.service_tier.is_some() && !self.mode.ephemeral {
            return Err(crate::CommandError::ServiceTierTarget);
        }
        if self.tool_lens.is_some() && !self.mode.ephemeral {
            return Err(crate::CommandError::ToolLensTarget);
        }
        if self.context_compiler.is_some()
            && !matches!(&self.connection, ConnectionChoice::Embedded { .. })
        {
            return Err(crate::CommandError::ContextCompilerTarget);
        }
        if matches!(self.prompt, PromptSource::BidiStdio)
            && (self.output != OutputMode::Jsonl
                || self.mode.ephemeral
                || self.mode.background
                || self.mode.resident
                || self.output_schema.is_some()
                || self.max_steps.is_some()
                || self.max_budget_usd.is_some()
                || self.background_timeout.is_some()
                || self.input_id.is_some()
                || !self.images.is_empty()
                || !self.files.is_empty())
        {
            return Err(crate::CommandError::BidiStdioTarget);
        }
        if self.mode.ephemeral
            && (!matches!(&self.connection, ConnectionChoice::Embedded { .. })
                || self.selector != SessionSelector::New
                || self.fork
                || self.mode.background
                || self.mode.resident
                || self.worktree.is_some())
        {
            return Err(crate::CommandError::EphemeralTarget);
        }
        if self.mode.ephemeral && self.background_timeout.is_some() {
            return Err(crate::CommandError::BackgroundTimeoutTarget);
        }
        Ok(())
    }

    fn into_bidi_run(self) -> BidiRun {
        BidiRun {
            connection: self.connection,
            selector: self.selector,
            title: self.title,
            reasoning: self.reasoning,
            reasoning_effort: self.reasoning_effort,
            context_compiler: self.context_compiler,
            selection: self.selection,
            fork: self.fork,
            worktree: self.worktree,
            preset: self.preset,
            session_mode: self.session_mode,
            auto: self.auto,
        }
    }

    pub(super) async fn execute(mut self, limits: CliLimits, host: &Host) -> u8 {
        let mut sink = output_sink(self.output, limits);
        if let Err(error) = self.validate_target() {
            return diagnostic_exit(&mut sink, ExitClass::Usage, &error);
        }
        let single_shot = match std::mem::replace(&mut self.prompt, PromptSource::Stdin) {
            PromptSource::BidiStdio => {
                return self.into_bidi_run().execute(limits, host, sink).await;
            }
            PromptSource::Argument(prompt) => SingleShotPrompt::Argument(prompt),
            PromptSource::Stdin => SingleShotPrompt::Stdin,
        };
        self.execute_single_shot(single_shot, limits, host, sink)
            .await
    }

    async fn execute_single_shot(
        self,
        single_shot: SingleShotPrompt,
        limits: CliLimits,
        host: &Host,
        mut sink: BoundedOutput<io::Stdout, io::Stderr>,
    ) -> u8 {
        let Self {
            connection,
            selector,
            input_id,
            images,
            files,
            output_schema,
            title,
            reasoning,
            reasoning_effort,
            service_tier,
            tool_lens,
            context_compiler,
            selection,
            max_steps,
            max_budget_usd,
            background_timeout,
            fork,
            worktree,
            preset,
            session_mode,
            auto,
            mode:
                RunMode {
                    ephemeral,
                    background,
                    resident,
                },
            ..
        } = self;
        let inputs = match inputs::PreparedInputs::prepare(images, files, output_schema).await {
            Ok(inputs) => inputs,
            Err(error) => return diagnostic_exit(&mut sink, error.exit_class(), &error),
        };
        let prompt = match single_shot {
            SingleShotPrompt::Argument(prompt) => prompt,
            SingleShotPrompt::Stdin => match read_stdin(limits).await {
                Ok(prompt) => prompt,
                Err(message) => return diagnostic_exit(&mut sink, ExitClass::Usage, &message),
            },
        };
        let prompt = match inputs.prompt(prompt) {
            Ok(prompt) => prompt,
            Err(error) => return diagnostic_exit(&mut sink, ExitClass::Usage, &error),
        };
        let local = !ephemeral && !matches!(connection, ConnectionChoice::Remote { .. });
        let connected = if ephemeral {
            ephemeral::connect_ephemeral(
                connection,
                limits,
                host,
                service_tier,
                tool_lens,
                context_compiler,
            )
            .await
        } else if background {
            connect_running(connection, limits, host).await
        } else {
            connect_with_compiler(connection, limits, host, context_compiler).await
        };
        match connected {
            Ok(client) => {
                let ephemeral_owner = ephemeral.then(|| client.clone());
                let runner = Runner::new(client)
                    .with_input_id(input_id)
                    .with_images(inputs.images)
                    .with_output_schema(inputs.schema)
                    .with_title(title)
                    .with_reasoning(reasoning)
                    .with_reasoning_effort(reasoning_effort)
                    .with_selection(selection)
                    .with_max_steps(max_steps)
                    .with_max_budget_usd(max_budget_usd)
                    .with_background_timeout(background_timeout)
                    .with_fork(fork)
                    .with_worktree(worktree)
                    .with_preset(preset)
                    .with_session_mode(session_mode)
                    .with_auto(auto)
                    .with_resident(resident);
                // Only a validated connection can authorize running an installed
                // program. Volatile runs never start external integrations.
                let autostart = local.then(crate::stateengine_runtime::Autostart::begin);
                let exit = if background {
                    match runner.start_background(selector, prompt, &mut sink).await {
                        Ok(_) => ExitClass::Success.code(),
                        Err(error) => diagnostic_exit(&mut sink, error.exit_class(), &error),
                    }
                } else {
                    run_foreground(runner, selector, prompt, sink, ephemeral_owner).await
                };
                if let Some(autostart) = autostart {
                    autostart.finish().await;
                }
                exit
            }
            Err(error) => diagnostic_exit(&mut sink, error.exit_class(), &error),
        }
    }
}

/// A background run's connection: only a service that outlives this
/// command. One this command would start, as a child or in its host, is
/// refused before anything starts.
async fn connect_running(
    connection: ConnectionChoice,
    limits: CliLimits,
    host: &Host,
) -> Result<ApiClient, CommandFailure> {
    let refused = || {
        let error = RunError::background_needs_persistent_service();
        CommandFailure::caused_by(error.exit_class(), error)
    };
    match connection {
        ConnectionChoice::Embedded { .. } => Err(refused()),
        ConnectionChoice::DefaultProfile => connection_client::running_default_profile(limits)
            .await?
            .ok_or_else(refused),
        connection => connect_with_compiler(connection, limits, host, None).await,
    }
}

async fn run_bidi_foreground(
    runner: Runner,
    selector: SessionSelector,
    mut output: BoundedOutput<io::Stdout, io::Stderr>,
) -> u8 {
    let (session, _attempts) = match runner.select_session(selector, output.receipt()).await {
        Ok(selected) => selected,
        Err(error) => return run_error_exit(&mut output, &error),
    };
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let mut task = tokio::spawn({
        let runner = runner.for_task();
        let session = session.clone();
        async move {
            let result = tokio::select! {
                result = runner.run_bidi_selected(session, &mut output) => Some(result),
                _stop = stopped => None,
            };
            (result, output)
        }
    });
    let (result, output) = tokio::select! {
        joined = &mut task => match joined {
            Ok((Some(result), output)) => (result.map(|()| None), Some(output)),
            Ok((None, output)) => (Err(RunError::CancellationRace), Some(output)),
            Err(error) => std::panic::resume_unwind(error.into_panic()),
        },
        signal = termination_signal() => {
            let _stop_result = stop.send(());
            let output = match tokio::time::timeout(CANCELLATION_HANDOFF, task).await {
                Ok(Ok((_stopped, output))) => Some(output),
                Ok(Err(error)) => std::panic::resume_unwind(error.into_panic()),
                Err(_blocked_in_write) => None,
            };
            let result = match signal {
                Ok(cause) => runner.cancel(session, cause).await.map(Some),
                Err(error) => Err(RunError::Signal(error.kind())),
            };
            (result, output)
        }
    };
    match (result, output) {
        (Ok(None), _) => ExitClass::Success.code(),
        (Ok(Some(receipt)), _) => receipt.exit.code(),
        (Err(RunError::Output(OutputError::BrokenPipe)), _) => ExitClass::Output.code(),
        (Err(error), Some(mut sink)) => run_error_exit(&mut sink, &error),
        (Err(error), None) => error.exit_class().code(),
    }
}

async fn run_foreground(
    runner: Runner,
    selector: SessionSelector,
    prompt: String,
    sink: BoundedOutput<io::Stdout, io::Stderr>,
    ephemeral_owner: Option<ApiClient>,
) -> u8 {
    let (result, mut sink) =
        run_with_cancellation(runner, selector, prompt, sink, termination_signal()).await;
    if let Some(owner) = ephemeral_owner {
        if let Err(cleanup) = ephemeral::close(&owner).await {
            let message = match &result {
                Ok(_) => cleanup.to_string(),
                Err(error) => format!("{error}; {cleanup}"),
            };
            return match sink.as_mut() {
                Some(sink) => diagnostic_exit(sink, ExitClass::Child, &message),
                None => ExitClass::Child.code(),
            };
        }
    }
    match (result, sink) {
        (Ok(receipt), Some(mut sink)) => receipt_exit(&mut sink, &receipt),
        (Err(error), Some(mut sink)) => run_error_exit(&mut sink, &error),
        // The output stayed with a write its reader is not
        // draining; the exit code alone reports the outcome.
        (Ok(receipt), None) => receipt.exit.code(),
        (Err(error), None) => error.exit_class().code(),
    }
}

/// Runs a prompt while keeping the termination signal reachable.
///
/// Output is written synchronously, so a stdout reader that stops draining
/// blocks the task doing the write. The run therefore owns the output on its
/// own task, and the signal is awaited here. On a signal the run is stopped and
/// hands the output back; if it cannot within [`CANCELLATION_HANDOFF`], it is
/// blocked in a write, and the Session is interrupted without it. The output is
/// returned only when it came back.
pub async fn run_with_cancellation<O, E, F>(
    runner: Runner,
    selector: SessionSelector,
    prompt: String,
    mut output: BoundedOutput<O, E>,
    signal: F,
) -> (Result<RunReceipt, RunError>, Option<BoundedOutput<O, E>>)
where
    O: Write + Send + 'static,
    E: Write + Send + 'static,
    F: Future<Output = io::Result<CancellationCause>>,
{
    let (session, attempts) = match runner.select_session(selector, output.receipt()).await {
        Ok(selected) => selected,
        Err(error) => return (Err(error), Some(output)),
    };
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let mut run = tokio::spawn({
        let runner = runner.for_task();
        let session = session.clone();
        async move {
            let result = tokio::select! {
                result = runner.run_selected(session, attempts, prompt, &mut output) => Some(result),
                _stop = stopped => None,
            };
            (result, output)
        }
    });
    tokio::select! {
        joined = &mut run => match joined {
            Ok((Some(result), output)) => (result, Some(output)),
            // Only the stop sent on a signal below ends a run early.
            Ok((None, output)) => (Err(RunError::CancellationRace), Some(output)),
            Err(error) => std::panic::resume_unwind(error.into_panic()),
        },
        signal = signal => {
            let _stop_result = stop.send(());
            let output = match tokio::time::timeout(CANCELLATION_HANDOFF, run).await {
                Ok(Ok((_stopped, output))) => Some(output),
                Ok(Err(error)) => std::panic::resume_unwind(error.into_panic()),
                Err(_blocked_in_write) => None,
            };
            let result = match signal {
                Ok(cause) => runner.cancel(session, cause).await,
                Err(error) => Err(RunError::Signal(error.kind())),
            };
            (result, output)
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum StdinError {
    #[error("stdin is not UTF-8")]
    NotUtf8(#[source] std::str::Utf8Error),
    #[error("stdin bound does not fit the platform")]
    UnrepresentableBound(#[source] std::num::TryFromIntError),
    #[error("stdin read failed: {0}")]
    Read(#[source] io::Error),
    #[error("stdin exceeded its {0}-byte bound")]
    TooLarge(usize),
}

async fn read_stdin(limits: CliLimits) -> Result<String, StdinError> {
    let bytes = read_stdin_bytes(limits).await?;
    String::from_utf8(bytes).map_err(|error| StdinError::NotUtf8(error.utf8_error()))
}

async fn read_stdin_bytes(limits: CliLimits) -> Result<Vec<u8>, StdinError> {
    let maximum = limits.values().stdin_bytes;
    let take = u64::try_from(maximum)
        .map_err(StdinError::UnrepresentableBound)?
        .saturating_add(1);
    let mut bytes = Vec::new();
    tokio::io::stdin()
        .take(take)
        .read_to_end(&mut bytes)
        .await
        .map_err(StdinError::Read)?;
    if bytes.len() > maximum {
        return Err(StdinError::TooLarge(maximum));
    }
    Ok(bytes)
}
