//! The one-shot shell uses the same cleanup job as exec_command and ConPTY.
use super::*;
use crate::tools::terminal::windows_diagnostics::{log_failure, Context};
use crate::tools::terminal::windows_job::ConfirmedJob;
use grapt_tools::local::terminal::shim_protocol::Evidence;
use std::os::windows::io::{AsHandle, OwnedHandle};
use std::sync::Arc;
use windows_spawn::{Command, CreationFlags, Stdio};

#[cfg(test)]
pub(in crate::tools) async fn supervise(
    command: Command,
    timeout_ms: u64,
    credentials: &[String],
    observed_ms: Option<u64>,
) -> Result<ShellOutcome, String> {
    let (_sender, cancellation) = ToolCancellation::channel();
    supervise_prepared(
        command,
        None,
        timeout_ms,
        (credentials, None),
        Some(ShellControl {
            observed_ms,
            cancellation,
            cleanup: ShellCleanup::default(),
        }),
    )
    .await
    .map_err(|error| error.to_string())
}

pub(in crate::tools) async fn supervise_prepared(
    mut command: Command,
    pending: Option<sandbox::windows::Pending>,
    timeout_ms: u64,
    (credentials, live): (&[String], Option<&Live>),
    mut control: Option<ShellControl>,
) -> Result<ShellOutcome, ShellWorkFailure> {
    let cwd = match command.get_current_dir() {
        Some(cwd) => cwd.to_path_buf(),
        None => std::env::current_dir().map_err(ShellWorkFailure::Workdir)?,
    };
    let context = Context::new(
        std::path::Path::new(command.get_program()),
        None,
        &cwd,
        control.as_ref().and_then(|control| control.observed_ms),
        "one-shot",
    );
    let job = ConfirmedJob::create_observed(&context)
        .map_err(|failure| ShellWorkFailure::WindowsSpawn(log_failure(failure)))?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let receipt = control
        .as_ref()
        .map(|control| control.cleanup.clone())
        .unwrap_or_default();
    let mut child = match job.spawn_tracked(&mut command, CreationFlags::NO_WINDOW, &context) {
        Ok(child) => child,
        Err(failure) => {
            // A failed resume can leave a suspended root inside the job.
            let terminated = job.terminate_observed(1);
            let confirmed = confirm(&job).await;
            receipt.settled(terminated.and(confirmed).map_err(Arc::new));
            return Err(ShellWorkFailure::WindowsSpawn(log_failure(failure)));
        }
    };
    drop(context);
    receipt.started();
    let captured = async {
        let enforcement = if let Some(pending) = pending {
            tokio::select! {
                result = pending.finish(child.id()) => result?,
                () = shell_cancelled(&mut control) => {
                    return Err(ShellWorkFailure::CancelledDuringStartup);
                }
            }
        } else {
            RealizedEnforcement::HarnessOnly
        };
        if let Some(live) = live {
            live.begin(enforcement.clone());
        }
        let captured = async {
            let stdout = child.stdout.take().ok_or(ShellWorkFailure::PipeAbsent("stdout"))?;
            let stderr = child.stderr.take().ok_or(ShellWorkFailure::PipeAbsent("stderr"))?;
            let stdout = tokio::process::ChildStdout::from_std(std::process::ChildStdout::from(
                duplicate(&stdout)?,
            ))
            .map_err(|source| ShellWorkFailure::PipeRegistration { pipe: "stdout", source })?;
            let stderr = tokio::process::ChildStderr::from_std(std::process::ChildStderr::from(
                duplicate(&stderr)?,
            ))
            .map_err(|source| ShellWorkFailure::PipeRegistration { pipe: "stderr", source })?;
            let waited = async {
                let (mut exit, cancelled, limit_ms) = tokio::select! {
                    biased;
                    exit = wait(&mut child) => (Some(exit.map_err(ShellWaitError::Observe)), false, timeout_ms),
                    limit_ms = Live::limit_reached(live, timeout_ms) => (None, false, limit_ms),
                    () = shell_cancelled(&mut control) => (None, true, timeout_ms),
                };
                let stopped = stop(&job, &mut child).await;
                if cancelled {
                    exit = Some(match &stopped {
                        Ok(status) => Ok(*status),
                        Err(reason) => Err(ShellWaitError::Stop(Arc::clone(reason))),
                    });
                }
                ShellWait { limit_ms, exit, cleanup: stopped.map(|_| ()), cancelled, receipt: receipt.clone() }
            };
            collect_shell(stdout, stderr, waited, (credentials, live), Vec::new(), || None).await
        }
        .await;
        captured
            .map(|mut outcome| {
                outcome.enforcement = enforcement.clone();
                outcome
            })
            .map_err(|source| ShellWorkFailure::SandboxRun {
                enforcement,
                source: Box::new(source),
            })
    }
    .await;
    if receipt.needs_stop() {
        let cleanup = stop(&job, &mut child).await.map(|_| ());
        receipt.settled(cleanup.clone());
        if let Err(cleanup) = cleanup {
            return Err(ShellWorkFailure::SetupCleanup {
                work: captured.err().map(Box::new),
                cleanup,
            });
        }
    }
    captured
}

fn duplicate(source: &impl AsHandle) -> Result<OwnedHandle, ShellWorkFailure> {
    filedescriptor::FileDescriptor::dup(&source.as_handle())
        .and_then(|handle| handle.as_file())
        .map(OwnedHandle::from)
        .map_err(ShellWorkFailure::PipeDuplication)
}

async fn wait(child: &mut windows_spawn::Child) -> std::io::Result<std::process::ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn stop(
    job: &ConfirmedJob,
    child: &mut windows_spawn::Child,
) -> Result<std::process::ExitStatus, Arc<ShellCleanupError>> {
    let terminated = job.terminate_observed(1);
    let reaped = match tokio::time::timeout(terminal::STOP_SETTLE_BOUND, wait(child)).await {
        Ok(Ok(status)) => Ok(status),
        Ok(Err(error)) => Err(ShellCleanupError::RootWait(error)),
        Err(error) => Err(ShellCleanupError::WindowsRootTimeout(error)),
    };
    let confirmed = confirm(job).await;
    terminated
        .and(reaped)
        .and_then(|status| confirmed.map(|()| status))
        .map_err(Arc::new)
}

async fn confirm(job: &ConfirmedJob) -> Result<(), ShellCleanupError> {
    let deadline = tokio::time::Instant::now() + terminal::stop::CONFIRM_BOUND;
    loop {
        match job.observe_cleanup(tokio::time::Instant::now() >= deadline) {
            Evidence::Confirmed => return Ok(()),
            Evidence::Unconfirmed(error) => return Err(error),
            Evidence::Pending => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
}
