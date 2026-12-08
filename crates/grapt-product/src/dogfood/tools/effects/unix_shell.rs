//! Unix shell supervision shares the effect owner and bounded capture path.
use super::{collect_shell, containment_notice, shell_cancelled, ShellOutcome, ShellWait};
use crate::dogfood::process_control::{
    CleanupResult, ShellCleanup, ShellCleanupError, ShellControl,
};
#[cfg(target_os = "linux")]
use crate::dogfood::tools::sandbox;
use crate::tools_local::terminal::STOP_SETTLE_BOUND;
use grapt_types::RealizedEnforcement;
use std::sync::Arc;
use std::time::Duration;

#[cfg(test)]
pub(in crate::dogfood::tools) async fn supervise(
    command: tokio::process::Command,
    timeout_ms: u64,
    group: Result<processkit::ProcessGroup, String>,
    credentials: &[String],
) -> Result<ShellOutcome, String> {
    supervise_prepared(
        command,
        timeout_ms,
        group,
        credentials,
        #[cfg(target_os = "linux")]
        None,
        None,
    )
    .await
}

/// The registered owner keeps this future alive until explicit cleanup completes.
pub(in crate::dogfood::tools) async fn supervise_prepared(
    command: tokio::process::Command,
    timeout_ms: u64,
    group: Result<processkit::ProcessGroup, String>,
    credentials: &[String],
    #[cfg(target_os = "linux")] pending: Option<sandbox::posix::Pending>,
    mut control: Option<ShellControl>,
) -> Result<ShellOutcome, String> {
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
            let pid = child.id().ok_or("sandbox helper has no PID")?;
            tokio::select! {
                result = pending.finish(pid) => result?,
                () = shell_cancelled(&mut control) => {
                    return Err("shell cancelled during sandbox startup".into());
                }
            }
        } else {
            RealizedEnforcement::HarnessOnly
        };
        let stdout = child.stdout.take().ok_or("shell stdout was absent")?;
        let stderr = child.stderr.take().ok_or("shell stderr was absent")?;
        let waited = async {
            let (observed, cancelled) = tokio::select! {
                biased;
                exit = tokio::time::timeout(Duration::from_millis(timeout_ms), root_exited(&mut child)) => (exit.ok(), false),
                () = shell_cancelled(&mut control) => (None, true),
            };
            let (reaped, cleanup) = stop(
                &mut child,
                group.as_ref(),
                #[cfg(target_os = "linux")]
                plan.as_ref(),
            )
            .await;
            let exit = match observed {
                Some(Err(error)) => Some(Err(error)),
                Some(Ok(())) => Some(reaped.map_err(std::io::Error::other)),
                None if cancelled => Some(reaped.map_err(std::io::Error::other)),
                None => None,
            };
            ShellWait { exit, cleanup, cancelled, receipt: receipt.clone() }
        };
        let captured = collect_shell(stdout, stderr, waited, credentials, notices, timeout_ms).await;
        #[cfg(target_os = "linux")]
        let captured = captured
            .map(|mut outcome| {
                outcome.enforcement = enforcement.clone();
                outcome
            })
            .map_err(|reason| sandbox::failure(&enforcement, &reason, Some(true)));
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

/// Spawn the command inside a process group when one is available, recording
/// the containment notice; a failed launch settles the cleanup receipt.
async fn spawn_contained(
    mut command: tokio::process::Command,
    group: Result<processkit::ProcessGroup, String>,
    receipt: &ShellCleanup,
    notices: &mut Vec<String>,
) -> Result<(tokio::process::Child, Option<processkit::ProcessGroup>), String> {
    match group {
        Ok(group) => {
            notices.extend(containment_notice(group.mechanism()).map(str::to_owned));
            let child = match group.spawn(command) {
                Ok(child) => child,
                Err(error) => {
                    let cleanup = receipt.failed_spawn(&group, &error).await;
                    return Err(match cleanup {
                        Ok(()) => format!("shell spawn failed: {error}"),
                        Err(cleanup) => format!(
                            "shell spawn failed: {error}; shell cleanup unconfirmed: {cleanup}"
                        ),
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
                    let error = Arc::new(error);
                    let cleanup = ShellCleanupError::UncontainedLaunch(error.clone());
                    let reason = format!("shell spawn failed: {error}; {cleanup}");
                    receipt.settled(Err(Arc::new(cleanup)));
                    return Err(reason);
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
    captured: Result<ShellOutcome, String>,
) -> Result<ShellOutcome, String> {
    if receipt.pending() {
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
            let reason = captured
                .err()
                .unwrap_or_else(|| "shell setup failed".into());
            #[cfg(target_os = "linux")]
            return Err(sandbox::posix::failed_cleanup(
                &reason,
                &cleanup.to_string(),
            ));
            #[cfg(not(target_os = "linux"))]
            return Err(format!("{reason}; shell cleanup unconfirmed: {cleanup}"));
        }
    }
    captured
}

async fn stop(
    child: &mut tokio::process::Child,
    group: Option<&processkit::ProcessGroup>,
    #[cfg(target_os = "linux")] plan: Option<&sandbox::Plan>,
) -> (
    Result<std::process::ExitStatus, Arc<std::io::Error>>,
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
            let error = Arc::new(error);
            (
                Err(Arc::clone(&error)),
                Err(ShellCleanupError::RootWait(error)),
            )
        }
        Err(error) => (
            Err(Arc::new(std::io::Error::other(
                "shell root reap was not confirmed",
            ))),
            Err(ShellCleanupError::ShellReapTimeout(error)),
        ),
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
        .and(reaped_cleanup)
        .and(settled)
        .map_err(Arc::new);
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
        crate::dogfood::process_control::macos::root_exited(child).await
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
            processkit::Mechanism::ProcessGroup => {
                crate::dogfood::process_control::linux::group_running(
                    leader.ok_or(ShellCleanupError::ShellLeaderMissing)?,
                    deadline,
                )
                .await
                .map_err(ShellCleanupError::LinuxCensus)?
            }
            #[cfg(target_os = "macos")]
            processkit::Mechanism::ProcessGroup => {
                crate::dogfood::process_control::macos::group_running(
                    leader.ok_or(ShellCleanupError::ShellLeaderMissing)?,
                    deadline,
                )
                .await
                .map_err(ShellCleanupError::MacCensus)?
            }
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
