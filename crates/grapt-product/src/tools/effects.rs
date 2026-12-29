//! Running one approved built-in effect, and the bounded filesystem and shell
//! primitives underneath it.
//!
//! Split out of `tools.rs` under the workspace god-file ceiling. Deciding
//! WHETHER an effect may happen lives with the permission runner; this is what
//! happens once it may.

pub(super) mod developer_help;
pub(super) mod integration;
#[cfg(not(windows))]
mod unix_shell;
#[cfg(windows)]
pub(super) mod windows_shell;
#[cfg(all(not(windows), test))]
pub(super) use crate::process_control::disclosure::containment_notice;
#[cfg(all(not(windows), test))]
pub(super) use unix_shell::supervise as supervise_shell;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use grapt_runtime::BoundedToolInput;
use tokio::io::AsyncRead;

#[cfg(windows)]
use super::terminal;
mod live;
mod owned;
mod shell_output;
use super::{
    coding, decode_tool_input, native_failure, path_text, protected_paths, sandbox,
    shell_environment, EditArguments, EffectTarget, PreparedEffect, ShellArguments, ToolInputError,
    FILE_EFFECT_MAX_BYTES, INTEGRATION_COMMAND_TOOL,
};

#[derive(Debug, thiserror::Error)]
pub(super) enum EditEffectError {
    #[error("{0}")]
    Input(#[from] ToolInputError),
    #[error("{0}")]
    Resolve(#[from] super::paths::ResolveError),
    #[error("edit target changed after authorization")]
    TargetChanged,
    #[error("edit stat failed: {0}")]
    Stat(#[source] std::io::Error),
    #[error("edit target exceeds the product bound")]
    TooLarge,
    #[error("edit read failed or target is not UTF-8: {0}")]
    Read(#[source] grapt_tools::local::BoundedReadError),
    #[error("edit read failed or target is not UTF-8: {0}")]
    Encoding(#[source] std::string::FromUtf8Error),
    #[error("edit old_text not found in {path}; reread the file and copy the exact text")]
    OldTextNotFound {
        path: String,
        before: String,
        wanted: String,
    },
    #[error("edit old_text occurs {count} times in {path}; add surrounding lines to make it unique or set replace_all=true")]
    AmbiguousOldText { path: String, count: usize },
    #[error("edited {path} would exceed the {FILE_EFFECT_MAX_BYTES}-byte file bound")]
    OutputTooLarge { path: String },
    #[error("edit receipt lost its exact match")]
    LostMatch,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum IntegrationCommandPrepareError {
    #[error("integration command input is not JSON: {0}")]
    NotJson(#[source] serde_json::Error),
    #[error("integration command argv must hold 1..={max} parts")]
    ArgvBound { max: usize },
    #[error("integration command argv part is invalid")]
    InvalidPart,
}
#[cfg(not(windows))]
use crate::process_control::disclosure::Reader;
use crate::process_control::{CleanupResult, ShellCleanup, ShellCleanupError, ShellControl};
#[cfg(test)]
use grapt_runtime::ToolCancellation;
use grapt_types::{
    CapabilityId, EffectClass, EgressAuthority, FilesystemAuthority, PathIdentity, ProgramIdentity,
    RealizedEnforcement, ResolvedCapability,
};
pub(super) use live::Live;
#[cfg(not(windows))]
use owned::cleanup_cause;
pub(super) use owned::ShellWorkFailure;
pub(super) use owned::{run_shell_detachable, run_shell_owned};
use shell_output::{drain_into, notice_suffix, render_shell_output_with_suffix};
#[cfg(test)]
pub(super) use shell_output::{render_shell_output, SHELL_OUTPUT_MAX_BYTES};
pub(super) use shell_output::{BoundedStream, ShellOutcome, ShellRenderError};
#[cfg(not(windows))]
use std::process::Stdio;
use std::time::Duration;

#[cfg(test)]
pub(super) fn run_edit(
    root: &Path,
    expected: &Path,
    input: &BoundedToolInput,
) -> Result<Vec<u8>, String> {
    Ok(prepare_edit(root, expected, input)
        .map_err(|error| error.to_string())?
        .run_bytes(root)?)
}

pub(super) fn prepare_edit(
    root: &Path,
    expected: &Path,
    input: &BoundedToolInput,
) -> Result<coding::file_effects::PreparedFile, EditEffectError> {
    let args: EditArguments = decode_tool_input(input)?;
    let target = super::paths::resolve_existing_allowing_external(root, &args.path, true)?;
    if target != expected {
        return Err(EditEffectError::TargetChanged);
    }
    let metadata = std::fs::metadata(&target).map_err(EditEffectError::Stat)?;
    if metadata.len() > FILE_EFFECT_MAX_BYTES {
        return Err(EditEffectError::TooLarge);
    }
    let bytes = grapt_tools::local::read_below(root, &target, FILE_EFFECT_MAX_BYTES)
        .map_err(EditEffectError::Read)?;
    let before = String::from_utf8(bytes).map_err(EditEffectError::Encoding)?;
    let endings = coding::patch::FileEndings::of(&before);
    let old = endings.apply(args.old_text.as_str());
    let new_text = endings.apply(&args.new_text);
    let replace_all = args.replace_all.unwrap_or(false);
    let replacements = before.matches(old.as_ref()).count();
    if replacements == 0 {
        return Err(EditEffectError::OldTextNotFound {
            path: args.path,
            before,
            wanted: old.into_owned(),
        });
    }
    if replacements > 1 && !replace_all {
        return Err(EditEffectError::AmbiguousOldText {
            path: args.path,
            count: replacements,
        });
    }
    // Size the result before building it: replace_all multiplies new_text.
    let after_len = replacements
        .checked_mul(new_text.len())
        .and_then(|added| (before.len() - replacements * old.len()).checked_add(added));
    if after_len.is_none_or(|length| length as u64 > FILE_EFFECT_MAX_BYTES) {
        return Err(EditEffectError::OutputTooLarge { path: args.path });
    }
    let after = before.replace(old.as_ref(), &new_text);
    let file = coding::file_effects::edit_file_metadata(&args.path, &before, &old, &new_text)
        .ok_or(EditEffectError::LostMatch)?;
    let output = serde_json::json!({
        "path": path_text(&target),
        "beforeBytes": before.len(),
        "afterBytes": after.len(),
        "sha256": coding::patch::sha256(after.as_bytes()),
        "exactReplacements": replacements,
        "files": [file],
    })
    .to_string()
    .into_bytes();
    Ok(coding::file_effects::PreparedFile::edit(
        target,
        args.path,
        before.into_bytes(),
        after.into_bytes(),
        output,
    ))
}

#[cfg(test)]
pub(super) async fn run_shell(
    root: &Path,
    expected: &str,
    program: &Path,
    environment: &shell_environment::Environment,
    input: &BoundedToolInput,
    credentials: &[String],
    observed_ms: Option<u64>,
) -> Result<ShellOutcome, String> {
    let (_sender, cancellation) = ToolCancellation::channel();
    run_shell_cancellable(
        ShellRequest {
            root,
            expected,
            program,
            environment,
            input,
            credentials,
            background: None,
            #[cfg(not(windows))]
            reader: None,
        },
        ShellControl {
            observed_ms,
            cancellation,
            cleanup: ShellCleanup::default(),
        },
    )
    .await
    .map_err(|error| error.to_string())
}

/// One authorized shell call and what it runs under.
pub(super) struct ShellRequest<'a> {
    pub(super) root: &'a Path,
    pub(super) expected: &'a str,
    pub(super) program: &'a Path,
    pub(super) environment: &'a shell_environment::Environment,
    pub(super) input: &'a BoundedToolInput,
    pub(super) credentials: &'a [String],
    pub(super) background: Option<Background<'a>>,
    #[cfg(not(windows))]
    pub(super) reader: Option<&'a Reader>,
}

/// For a command that may outlive its call: where its output shows meanwhile,
/// and how long it may run in all. The call's own `timeout_ms` then bounds only
/// how long the call waits. It stops the command only if that may not go on.
#[derive(Clone, Copy)]
pub(super) struct Background<'a> {
    pub(super) live: &'a Live,
    pub(super) lifetime_ms: u64,
}

/// The session shell owner retains this future through cleanup receipt capture.
pub(super) async fn run_shell_cancellable(
    request: ShellRequest<'_>,
    control: ShellControl,
) -> Result<ShellOutcome, ShellWorkFailure> {
    let ShellRequest {
        root,
        expected,
        program,
        environment,
        input,
        credentials,
        background,
        #[cfg(not(windows))]
        reader,
    } = request;
    if control.cancellation.cancelled_by().is_some() {
        return Err(ShellWorkFailure::CancelledBeforeLaunch);
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    if environment.sandbox().is_some() {
        return Err(ShellWorkFailure::SandboxUnsupported);
    }
    let args: ShellArguments = decode_tool_input(input)?;
    let _ = args.description;
    if args.command.as_str() != expected {
        return Err(ShellWorkFailure::ArgvChanged);
    }
    let timeout_ms = background.map_or_else(|| args.wait_ms(), |background| background.lifetime_ms);
    let launch = ShellLaunch {
        root,
        program,
        environment,
        command: args.command.as_str(),
        timeout_ms,
        credentials,
        live: background.map(|background| background.live),
        #[cfg(not(windows))]
        reader,
    };
    let mut outcome = launch.supervise(control).await.map_err(|mut failure| {
        // The model is shown the end of a timed-out command's stderr only.
        if let Some(stderr) = failure.timed_out_stderr() {
            for note in environment.sandbox_notes(stderr.as_bytes(), sandbox::CommandEnd::TimedOut)
            {
                stderr.push_str(&format!("\n[{note}]"));
            }
        }
        failure
    })?;
    if !environment.msys_executables().is_empty() {
        // This effect is reachable only through the separately logged MSYS
        // permission and the command's ordinary authorization.
        outcome.enforcement = environment.intended();
    }
    let end = if outcome.status.success() {
        sandbox::CommandEnd::Unfailed
    } else {
        sandbox::CommandEnd::Failed
    };
    outcome
        .notices
        .extend(environment.sandbox_notes(&outcome.err.bytes, end));
    if outcome.status.code().is_some_and(|code| code != 0) {
        outcome.notices.extend(developer_help::failures(
            &outcome.out.bytes,
            &outcome.err.bytes,
        ));
    }
    Ok(outcome)
}

/// One authorized shell command, ready for its platform's native spawner.
struct ShellLaunch<'a> {
    root: &'a Path,
    program: &'a Path,
    environment: &'a shell_environment::Environment,
    command: &'a str,
    timeout_ms: u64,
    credentials: &'a [String],
    live: Option<&'a Live>,
    #[cfg(not(windows))]
    reader: Option<&'a Reader>,
}

impl ShellLaunch<'_> {
    #[cfg(not(windows))]
    async fn supervise(&self, control: ShellControl) -> Result<ShellOutcome, ShellWorkFailure> {
        let Self {
            root,
            program,
            environment,
            command: text,
            timeout_ms,
            credentials,
            live,
            reader,
        } = *self;
        let mut command = tokio::process::Command::new(program);
        command
            .args(shell_environment::shell_arguments(text))
            .current_dir(root)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .envs(environment.iter());
        #[cfg(target_os = "linux")]
        let pending = if let Some(plan) = environment.sandbox() {
            use sandbox::posix::command_line;
            let arguments = shell_environment::shell_arguments(text)
                .into_iter()
                .map(Into::into)
                .collect::<Vec<_>>();
            let line = command_line(program.as_os_str(), &arguments)?;
            let pending = sandbox::posix::prepare(
                plan,
                line,
                root.into(),
                environment.vars(),
                environment.write_targets(),
                timeout_ms,
            )?;
            // The installed helper starts before isolation: never load a
            // dynamic linker or shell hook from the command environment here.
            command = tokio::process::Command::new(
                std::env::current_exe().map_err(ShellWorkFailure::Helper)?,
            );
            command
                .args(pending.arguments())
                .current_dir(root)
                .env_clear()
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            Some(pending)
        } else {
            None
        };
        let group = processkit::ProcessGroup::new();
        unix_shell::supervise_prepared(
            command,
            timeout_ms,
            group,
            (credentials, live),
            reader,
            #[cfg(target_os = "linux")]
            pending,
            Some(control),
        )
        .await
    }

    #[cfg(windows)]
    async fn supervise(&self, control: ShellControl) -> Result<ShellOutcome, ShellWorkFailure> {
        let Self {
            root,
            program,
            environment,
            command: text,
            timeout_ms,
            credentials,
            live,
        } = *self;
        let mut command = if let Some((program, tail)) = environment.msys_launch() {
            let mut command = windows_spawn::Command::new(terminal::launch_path(program)?);
            command.raw_arg(tail);
            command
        } else {
            let mut command = windows_spawn::Command::new(terminal::launch_path(program)?);
            // cmd /S removes the framing pair; preserve approved text verbatim.
            command
                .args(["/D", "/S", "/C"])
                .raw_arg(format!("\"{text}\""));
            command
        };
        command
            .current_dir(terminal::shell_cwd(root, true)?)
            .env_clear()
            .envs(environment.iter());
        let pending = if let Some(plan) = environment.sandbox() {
            use sandbox::windows::{broker_directory, broker_environment, quote};
            let line = format!(
                "{} /D /S /C \"{text}\"",
                quote(terminal::launch_path(program)?.as_os_str())
                    .map_err(ShellWorkFailure::prepare_windows_sandbox)?,
            );
            let pending = sandbox::windows::prepare(
                plan,
                line,
                terminal::shell_cwd(root, true)?,
                environment.vars(),
                environment.write_targets(),
                timeout_ms,
            )
            .map_err(ShellWorkFailure::prepare_windows_sandbox)?;
            let image = std::env::current_exe().map_err(ShellWorkFailure::Helper)?;
            command = windows_spawn::Command::new(&image);
            command
                .args(pending.arguments())
                .current_dir(
                    broker_directory(&image).map_err(ShellWorkFailure::prepare_windows_sandbox)?,
                )
                .env_clear()
                .envs(broker_environment());
            Some(pending)
        } else {
            None
        };
        windows_shell::supervise_prepared(
            command,
            pending,
            timeout_ms,
            (credentials, live),
            Some(control),
        )
        .await
    }
}

/// How long output keeps draining after the command ends or is killed.
pub(super) const SHELL_DRAIN_GRACE: Duration = Duration::from_secs(2);

/// Closing the owner channel also cancels; an absent channel is test-only.
async fn shell_cancelled(control: &mut Option<ShellControl>) {
    match control {
        Some(control) if control.cancellation.cancelled_by().is_some() => {}
        Some(control) => {
            let _source = control.cancellation.changed().await;
        }
        None => std::future::pending().await,
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ShellWaitError {
    #[error("{0}")]
    Observe(#[from] std::io::Error),
    #[cfg(not(windows))]
    #[error("{}", cleanup_cause(.0))]
    Reap(#[source] Arc<ShellCleanupError>),
    #[cfg(not(windows))]
    #[error("shell root reap was not confirmed")]
    ReapTimeout(#[source] Arc<ShellCleanupError>),
    #[cfg(windows)]
    #[error("{0}")]
    Stop(#[source] Arc<ShellCleanupError>),
}

struct ShellWait {
    /// The limit that applied, whether or not the command reached it.
    limit_ms: u64,
    exit: Option<Result<std::process::ExitStatus, ShellWaitError>>,
    cleanup: CleanupResult,
    cancelled: bool,
    receipt: ShellCleanup,
}

/// Capture the same bounded output and drain grace for both native spawners.
/// `unsaid` is what a Session hears once: it is asked for only when a result
/// that is read will carry it, so that no stopped or lost command uses it up.
async fn collect_shell(
    mut stdout: impl AsyncRead + Unpin + Send + 'static,
    mut stderr: impl AsyncRead + Unpin + Send + 'static,
    waited: impl std::future::Future<Output = ShellWait>,
    (credentials, live): (&[String], Option<&Live>),
    mut notices: Vec<String>,
    unsaid: impl FnOnce() -> Option<&'static str>,
) -> Result<ShellOutcome, ShellWorkFailure> {
    let mut out = BoundedStream::default();
    let mut err = BoundedStream::default();
    let mut stdout_tail = native_failure::Stderr::keeping(credentials, "stdout", 4096);
    let mut stderr_tail = native_failure::Stderr::new(credentials);
    let ended = tokio::sync::Notify::new();
    let waited = async {
        let result = waited.await;
        ended.notify_one();
        result
    };
    // Bound the caller's wait for output even if a survivor keeps writing.
    let drained = async {
        let drains = async {
            tokio::try_join!(
                drain_into(&mut stdout, &mut out, |bytes| {
                    stdout_tail.push(bytes);
                    if let Some(live) = live {
                        live.stdout(bytes);
                    }
                }),
                drain_into(&mut stderr, &mut err, |bytes| {
                    stderr_tail.push(bytes);
                    if let Some(live) = live {
                        live.stderr(bytes);
                    }
                })
            )?;
            Ok(())
        };
        let grace = async {
            ended.notified().await;
            tokio::time::sleep(SHELL_DRAIN_GRACE).await;
        };
        tokio::select! {
            drained = drains => Some(drained),
            () = grace => None,
        }
    };
    let (waited, drained) = tokio::join!(waited, drained);
    let drained = drained
        .map(|result| result.map_err(|error| Arc::new(ShellCleanupError::OutputDrain(error))));
    // A reaped tree does not prove an escaped writer has closed its pipes.
    // Stop retaining bytes at the deadline, but keep draining both to EOF.
    let drain_timed_out = drained.is_none() && waited.cleanup.is_ok();
    if drain_timed_out {
        waited.receipt.draining(async move {
            let mut out_sink = tokio::io::sink();
            let mut err_sink = tokio::io::sink();
            let (out, err) = tokio::join!(
                tokio::io::copy(&mut stdout, &mut out_sink),
                tokio::io::copy(&mut stderr, &mut err_sink),
            );
            out.and(err)
                .map(|_| ())
                .map_err(|error| Arc::new(ShellCleanupError::OutputDrain(error)))
        });
    } else {
        waited.receipt.settled(
            waited
                .cleanup
                .clone()
                .and(drained.clone().unwrap_or(Ok(()))),
        );
    }
    let lost =
        matches!(waited.exit, Some(Err(_))) || matches!(drained, Some(Err(_))) || waited.cancelled;
    if !lost {
        notices.extend(unsaid().map(str::to_owned));
    }
    let captured = conclude_shell(
        ShellRun {
            stdout_tail: Some(stdout_tail.text()),
            stderr_tail: Some(stderr_tail.text()),
            exit: waited.exit,
            cleanup: waited.cleanup,
            drained,
            out,
            err,
        },
        notices,
        waited.limit_ms,
    );
    if waited.cancelled {
        return Err(match captured {
            Ok(outcome) => ShellWorkFailure::CancelledAfterExit(
                String::from_utf8_lossy(&outcome.model_output()?).into_owned(),
            ),
            Err(reason) => ShellWorkFailure::Cancelled(Box::new(reason)),
        });
    }
    match captured {
        Ok(outcome) if drain_timed_out => Err(ShellWorkFailure::unconfirmed(outcome)),
        result => result,
    }
}

/// What one supervised shell run observed.
pub(super) struct ShellRun {
    pub(super) stdout_tail: Option<String>,
    pub(super) stderr_tail: Option<String>,
    /// `None` when the command timed out.
    pub(super) exit: Option<Result<std::process::ExitStatus, ShellWaitError>>,
    pub(super) cleanup: CleanupResult,
    /// `None` when draining was cut off after the grace period.
    pub(super) drained: Option<CleanupResult>,
    pub(super) out: BoundedStream,
    pub(super) err: BoundedStream,
}

/// The tool result for a run, disclosing whatever supervision could not guarantee.
pub(super) fn conclude_shell(
    run: ShellRun,
    mut notices: Vec<String>,
    timeout_ms: u64,
) -> Result<ShellOutcome, ShellWorkFailure> {
    let ShellRun {
        stdout_tail,
        stderr_tail,
        exit,
        cleanup,
        drained,
        out,
        err,
    } = run;
    let output_cleanup = match drained {
        Some(drained) => {
            drained.map_err(ShellWorkFailure::OutputRead)?;
            Ok(())
        }
        None => {
            notices.push(format!(
                "output collection stopped {} ms after the command ended because its output pipes were still open",
                SHELL_DRAIN_GRACE.as_millis()
            ));
            Err(Arc::new(ShellCleanupError::OutputDrainTimeout))
        }
    };
    if let Err(error) = &cleanup {
        notices.push(format!(
            "killing the command's processes failed ({error}); some may still be running"
        ));
    }
    let Some(exit) = exit else {
        let shown = |tail: Option<String>, stream: &BoundedStream| {
            tail.unwrap_or_else(|| String::from_utf8_lossy(&stream.bytes).into_owned())
        };
        let suffix = notice_suffix(&notices);
        let stdout = shown(stdout_tail, &out) + &suffix;
        let stderr = shown(stderr_tail, &err);
        let output = render_shell_output_with_suffix(out, err, &suffix)?;
        return Err(ShellWorkFailure::TimedOut {
            timeout_ms,
            stdout,
            stderr,
            output: String::from_utf8_lossy(&output).into_owned(),
            notices,
            cleanup: cleanup.and(output_cleanup).err(),
        });
    };
    let status = exit.map_err(ShellWorkFailure::Wait)?;
    Ok(ShellOutcome {
        enforcement: RealizedEnforcement::HarnessOnly,
        stderr_tail,
        status,
        cleanup: cleanup.and(output_cleanup),
        out,
        err,
        notices,
    })
}

#[cfg(windows)]
pub(super) fn isolated_environment_names() -> Vec<String> {
    vec!["SystemRoot".to_owned()]
}

#[cfg(not(windows))]
pub(super) fn isolated_environment_names() -> Vec<String> {
    Vec::new()
}

/// Prepare the exact-argv effect for one plugin integration command method.
pub(super) fn prepare_integration_command(
    root: &Path,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, IntegrationCommandPrepareError> {
    const MAX_PARTS: usize = 32;
    const MAX_PART_BYTES: usize = 4096;
    let value: serde_json::Value = serde_json::from_slice(input.as_bytes())
        .map_err(IntegrationCommandPrepareError::NotJson)?;
    let argv = value
        .get("argv")
        .and_then(serde_json::Value::as_array)
        .filter(|parts| !parts.is_empty() && parts.len() <= MAX_PARTS)
        .ok_or(IntegrationCommandPrepareError::ArgvBound { max: MAX_PARTS })?
        .iter()
        .map(|part| {
            part.as_str()
                .filter(|part| !part.is_empty() && part.len() <= MAX_PART_BYTES)
                .map(str::to_owned)
                .ok_or(IntegrationCommandPrepareError::InvalidPart)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let root_text = path_text(root);
    let program = ProgramIdentity::new(
        PathIdentity::canonical(argv[0].clone()),
        argv[1..].to_vec(),
        PathIdentity::canonical(root_text.clone()),
        isolated_environment_names(),
    );
    let resolved = ResolvedCapability::new(
        EffectClass::ProcessSpawn,
        Some(program),
        FilesystemAuthority::new(
            vec![PathIdentity::canonical(root_text.clone())],
            vec![PathIdentity::canonical(root_text)],
            protected_paths(root),
        ),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    );
    Ok(PreparedEffect {
        capability: CapabilityId::derive(&resolved),
        resource: grapt_permission::command_safety::quoted_argv(&argv),
        target: EffectTarget::IntegrationCommand { argv },
        // Its own action: this argv runs outside the shell sandbox, so a
        // standing shell approval never covers it.
        action: INTEGRATION_COMMAND_TOOL.to_owned(),
    })
}

#[cfg(all(test, unix))]
mod drain_tests;
