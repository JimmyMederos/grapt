//! Unix shell supervision shares the effect owner and bounded capture path.
use super::{
    collect_shell, shell_cancelled, Live, ShellOutcome, ShellWait, ShellWaitError, ShellWorkFailure,
};
use crate::process_control::disclosure::{unsaid, Reader};
use crate::process_control::{CleanupResult, ShellCleanup, ShellCleanupError, ShellControl};
#[cfg(target_os = "linux")]
use crate::tools::sandbox;
use grapt_tools::local::terminal::STOP_SETTLE_BOUND;
use grapt_types::RealizedEnforcement;
use std::sync::Arc;
use std::time::Duration;

#[cfg(test)]
pub(in crate::tools) async fn supervise(
    command: tokio::process::Command,
    timeout_ms: u64,
    group: Result<processkit::ProcessGroup, processkit::Error>,
    credentials: &[String],
) -> Result<ShellOutcome, String> {
    supervise_prepared(
        command,
        timeout_ms,
        group,
        (credentials, None),
        None,
        #[cfg(target_os = "linux")]
        None,
        None,
    )
    .await
    .map_err(|error| error.to_string())
}

/// The registered owner keeps this future alive until explicit cleanup completes.
pub(in crate::tools) async fn supervise_prepared(
    command: tokio::process::Command,
    timeout_ms: u64,
    group: Result<processkit::ProcessGroup, processkit::Error>,
    (credentials, live): (&[String], Option<&Live>),
    reader: Option<&Reader>,
    #[cfg(target_os = "linux")] pending: Option<sandbox::posix::Pending>,
    mut control: Option<ShellControl>,
) -> Result<ShellOutcome, ShellWorkFailure> {
    let mut notices = Vec::new();
    let receipt = control
        .as_ref()
        .map(|control| control.cleanup.clone())
        .unwrap_or_default();
    receipt.started();
    let (mut child, group) = spawn_contained(command, group, &receipt, &mut notices).await?;
    // Observation timestamps are needed only by the Windows spawner.
    let _observed_ms = control.as_ref().and_then(|control| control.observed_ms);
    #[cfg(target_os = "linux")]
    let plan = pending.as_ref().map(|pending| pending.plan().clone());
    let captured = async {
        #[cfg(target_os = "linux")]
        let enforcement = if let Some(pending) = pending {
            let pid = child.id().ok_or(ShellWorkFailure::HelperPidAbsent)?;
            tokio::select! {
                result = pending.finish(pid) => result?,
                () = shell_cancelled(&mut control) => {
                    return Err(ShellWorkFailure::CancelledDuringStartup);
                }
            }
        } else {
            RealizedEnforcement::HarnessOnly
        };
        if let Some(live) = live {
            #[cfg(target_os = "linux")]
            live.begin(enforcement.clone());
            #[cfg(not(target_os = "linux"))]
            live.begin(RealizedEnforcement::HarnessOnly);
        }
        let stdout = child
            .stdout
            .take()
            .ok_or(ShellWorkFailure::PipeAbsent("stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or(ShellWorkFailure::PipeAbsent("stderr"))?;
        let waited = async {
            let (observed, cancelled, limit_ms) = tokio::select! {
                biased;
                exit = root_exited(&mut child) => (Some(exit), false, timeout_ms),
                limit_ms = Live::limit_reached(live, timeout_ms) => (None, false, limit_ms),
                () = shell_cancelled(&mut control) => (None, true, timeout_ms),
            };
            let (reaped, cleanup) = stop(
                &mut child,
                group.as_ref(),
                #[cfg(target_os = "linux")]
                plan.as_ref(),
            )
            .await;
            let exit = match observed {
                Some(Err(error)) => Some(Err(ShellWaitError::Observe(error))),
                Some(Ok(())) => Some(reaped),
                None if cancelled => Some(reaped),
                None => None,
            };
            ShellWait {
                limit_ms,
                exit,
                cleanup,
                cancelled,
                receipt: receipt.clone(),
            }
        };
        let mechanism = group.as_ref().map(processkit::ProcessGroup::mechanism);
        let unsaid = || mechanism.and_then(|mechanism| unsaid(mechanism, reader));
        let output = (credentials, live);
        let captured = collect_shell(stdout, stderr, waited, output, notices, unsaid).await;
        #[cfg(target_os = "linux")]
        let captured = captured
            .map(|mut outcome| {
                outcome.enforcement = enforcement.clone();
                outcome
            })
            .map_err(|source| ShellWorkFailure::SandboxRun {
                enforcement,
                source: Box::new(source),
            });
        captured
    }
    .await;
    settle_setup_failure(
        &mut child,
        group.as_ref(),
        #[cfg(target_os = "linux")]
        plan.as_ref(),
        &receipt,
        captured,
    )
    .await
}

/// Spawn the command inside a process group, noting when none is available; a
/// failed launch settles the cleanup receipt.
async fn spawn_contained(
    mut command: tokio::process::Command,
    group: Result<processkit::ProcessGroup, processkit::Error>,
    receipt: &ShellCleanup,
    notices: &mut Vec<String>,
) -> Result<(tokio::process::Child, Option<processkit::ProcessGroup>), ShellWorkFailure> {
    match group {
        Ok(group) => {
            let child = match group.spawn(command) {
                Ok(child) => child,
                Err(error) => {
                    let cleanup = receipt.failed_spawn(&group, &error).await;
                    return Err(ShellWorkFailure::Spawn {
                        source: error,
                        cleanup: cleanup.err(),
                    });
                }
            };
            Ok((child, Some(group)))
        }
        Err(error) => {
            notices.push(format!(
                "process containment is unavailable ({error}); processes this command starts may outlive it"
            ));
            let child = match command.spawn() {
                Ok(child) => child,
                Err(error) => {
                    let cleanup = Arc::new(ShellCleanupError::UncontainedLaunch(error));
                    receipt.settled(Err(Arc::clone(&cleanup)));
                    return Err(ShellWorkFailure::UncontainedSpawn(cleanup));
                }
            };
            Ok((child, None))
        }
    }
}

/// Startup and pipe setup failures still owe an explicit stop and wait.
async fn settle_setup_failure(
    child: &mut tokio::process::Child,
    group: Option<&processkit::ProcessGroup>,
    #[cfg(target_os = "linux")] plan: Option<&sandbox::Plan>,
    receipt: &ShellCleanup,
    captured: Result<ShellOutcome, ShellWorkFailure>,
) -> Result<ShellOutcome, ShellWorkFailure> {
    if receipt.needs_stop() {
        let cleanup = stop(
            child,
            group,
            #[cfg(target_os = "linux")]
            plan,
        )
        .await
        .1;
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

async fn stop(
    child: &mut tokio::process::Child,
    group: Option<&processkit::ProcessGroup>,
    #[cfg(target_os = "linux")] plan: Option<&sandbox::Plan>,
) -> (
    Result<std::process::ExitStatus, ShellWaitError>,
    CleanupResult,
) {
    #[cfg(target_os = "linux")]
    if plan.is_some() {
        request_sandbox_stop(child).await;
    }
    // Always stop background jobs, even when the root exited successfully.
    let killed = group.map_or(Ok(()), |group| {
        group.kill_all().map_err(ShellCleanupError::GroupKill)
    });
    let requested = if cfg!(target_os = "macos") && group.is_some() && killed.is_ok() {
        // The group kill includes the reserved leader. A redundant PID signal
        // can reject that leader once it is a zombie; census and reap still owe
        // proof that the whole original group stopped.
        Ok(())
    } else {
        child.start_kill().map_err(ShellCleanupError::RootKill)
    };
    let deadline = tokio::time::Instant::now() + STOP_SETTLE_BOUND;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let confirmed = confirm(group, child.id(), deadline).await;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let confirmed = Err(ShellCleanupError::ShellConfirmationUnavailable);
    let (reaped, reaped_cleanup) = match tokio::time::timeout_at(deadline, child.wait()).await {
        Ok(Ok(status)) => (Ok(status), Ok(())),
        Ok(Err(error)) => {
            let error = Arc::new(ShellCleanupError::RootWait(error));
            (Err(ShellWaitError::Reap(Arc::clone(&error))), Err(error))
        }
        Err(error) => {
            let error = Arc::new(ShellCleanupError::ShellReapTimeout(error));
            (
                Err(ShellWaitError::ReapTimeout(Arc::clone(&error))),
                Err(error),
            )
        }
    };
    #[cfg(target_os = "linux")]
    let settled = match plan {
        Some(plan) => sandbox::posix::settle(plan)
            .await
            .map_err(ShellCleanupError::SandboxSettle),
        None => Ok(()),
    };
    #[cfg(not(target_os = "linux"))]
    let settled = Ok(());
    let cleanup = killed
        .and(requested)
        .and(confirmed)
        .map_err(Arc::new)
        .and(reaped_cleanup)
        .and(settled.map_err(Arc::new));
    (reaped, cleanup)
}

/// Give the sandbox helper time to stop PID 1 and reap its monitor before
/// the outer process-group cleanup escalates to SIGKILL.
#[cfg(target_os = "linux")]
async fn request_sandbox_stop(child: &mut tokio::process::Child) {
    use nix::sys::signal::{kill, Signal};
    use nix::sys::wait::{waitid, Id, WaitPidFlag, WaitStatus};
    let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) else {
        return;
    };
    let pid = nix::unistd::Pid::from_raw(pid);
    if matches!(
        waitid(
            Id::Pid(pid),
            WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT
        ),
        Ok(WaitStatus::StillAlive)
    ) && kill(pid, Signal::SIGTERM).is_ok()
    {
        // Keep the leader unreaped until group membership has been checked.
        let _grace = tokio::time::timeout(Duration::from_secs(1), root_exited(child)).await;
    }
}

async fn root_exited(child: &mut tokio::process::Child) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use nix::sys::wait::{waitid, Id, WaitPidFlag, WaitStatus};
        let pid = child
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .ok_or_else(|| std::io::Error::other("shell root identity is unavailable"))?;
        loop {
            let status = waitid(
                Id::Pid(nix::unistd::Pid::from_raw(pid)),
                WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT,
            )
            .map_err(std::io::Error::from)?;
            match status {
                WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _) => return Ok(()),
                WaitStatus::StillAlive => tokio::time::sleep(Duration::from_millis(10)).await,
                _ => {
                    return Err(std::io::Error::other(
                        "shell exit observation was not terminal",
                    ))
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        crate::process_control::macos::root_exited(child).await
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    child.wait().await.map(|_| ())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn confirm(
    group: Option<&processkit::ProcessGroup>,
    leader: Option<u32>,
    deadline: tokio::time::Instant,
) -> Result<(), ShellCleanupError> {
    let group = group.ok_or(ShellCleanupError::ShellContainmentMissing)?;
    loop {
        let running = match group.mechanism() {
            processkit::Mechanism::CgroupV2 => !group
                .members()
                .map_err(ShellCleanupError::ShellCgroupCensus)?
                .is_empty(),
            #[cfg(target_os = "linux")]
            processkit::Mechanism::ProcessGroup => crate::process_control::linux::group_running(
                leader.ok_or(ShellCleanupError::ShellLeaderMissing)?,
                deadline,
            )
            .await
            .map_err(ShellCleanupError::LinuxCensus)?,
            #[cfg(target_os = "macos")]
            processkit::Mechanism::ProcessGroup => crate::process_control::macos::group_running(
                leader.ok_or(ShellCleanupError::ShellLeaderMissing)?,
                deadline,
            )
            .await
            .map_err(ShellCleanupError::MacCensus)?,
            _ => return Err(ShellCleanupError::ShellWitnessMissing),
        };
        if !running {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(ShellCleanupError::ShellDescendantTimeout);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
