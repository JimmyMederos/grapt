//! A private readiness byte wakes attributed discovery without polling files.

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, ChildStdout};

use crate::discovery::MigrationLaunch;
use crate::{DiscoveredService, ServiceDiscovery};

#[derive(Debug, thiserror::Error)]
pub(super) enum ReadinessError {
    #[error("product readiness pipe closed before notification: {:?}", .0.kind())]
    PipeClosed(#[source] std::io::Error),
    #[error("product did not send its readiness notification")]
    InvalidNotification(u8),
    #[error("product readiness pipe is absent")]
    MissingPipe,
    #[error("{}", super::startup_feedback(*.pid, .source))]
    Discovery {
        pid: u32,
        #[source]
        source: crate::ReadinessWait,
    },
    #[error("{window}; child pid {0}", window = super::TERMINAL_WINDOW)]
    DeadlinePassed(u32),
    #[error("{window} (waited {}s); child pid {pid}", .waited.as_secs(), window = super::TERMINAL_WINDOW)]
    TimedOut {
        pid: u32,
        /// How long readiness was awaited, without the cleanup that followed.
        waited: std::time::Duration,
        #[source]
        source: tokio::time::error::Elapsed,
    },
    #[error("product exited before readiness ({0}); repair configuration or close the other profile owner")]
    Exited(std::process::ExitStatus),
    #[error("product state is unreadable: {:?}", .0.kind())]
    Wait(#[source] std::io::Error),
    #[error("product startup cancelled")]
    Cancelled,
    #[error("startup cancellation observer failed: {:?}", .0.kind())]
    CancelSignal(#[source] std::io::Error),
}

#[derive(Debug, thiserror::Error)]
pub(super) enum StartupError {
    #[error("{diagnostic}")]
    Refused {
        diagnostic: String,
        #[source]
        source: ReadinessError,
    },
    #[error("{}", super::preserved_refusal_with_cleanup_error(.diagnostic, .cleanup))]
    Cleanup {
        diagnostic: String,
        #[source]
        source: ReadinessError,
        cleanup: super::ChildCleanupError,
    },
}

async fn signal(input: &mut (impl AsyncRead + Unpin)) -> Result<(), ReadinessError> {
    let mut byte = [0];
    input
        .read_exact(&mut byte)
        .await
        .map_err(ReadinessError::PipeClosed)?;
    if byte[0] != 0x1e {
        // A startup refusal begins with JSON. Keep its first byte for
        // the existing bounded feedback decoder after draining the child.
        return Err(ReadinessError::InvalidNotification(byte[0]));
    }
    Ok(())
}

async fn discover(
    output: &mut Option<ChildStdout>,
    discovery: &ServiceDiscovery,
    pid: u32,
) -> Result<DiscoveredService, ReadinessError> {
    let input = output.as_mut().ok_or(ReadinessError::MissingPipe)?;
    signal(input).await?;
    // The notification is only a wakeup. Registration, credential, health,
    // publication stability and exact-child ownership still decide readiness.
    discovery
        .discover_for_child(pid)
        .await
        .map_err(|error| ReadinessError::Discovery {
            pid,
            source: crate::ReadinessWait::Discovery(error),
        })
}

pub(super) async fn start(
    child: &mut Child,
    discovery: &ServiceDiscovery,
    pid: u32,
    launch: Option<&MigrationLaunch>,
) -> Result<DiscoveredService, StartupError> {
    // Child::wait closes stdin. Hold the private control pipe independently
    // while observing process exit, then return both pipes to their owner.
    let control = child.stdin.take();
    let mut output = child.stdout.take();
    let ready = async {
        let mut window = discovery.launch_deadline(pid, launch);
        let discovered = discover(&mut output, discovery, pid);
        tokio::pin!(discovered);
        loop {
            match tokio::time::timeout_at(window.wake(), &mut discovered).await {
                Ok(result) if !window.expired() => return result,
                Ok(_) => return Err(ReadinessError::DeadlinePassed(pid)),
                // Only the elected child's advancing migration renews the
                // allowance; the notification and discovery stay the same.
                Err(_) if !window.expired() => window.renew().await,
                Err(source) => {
                    return Err(ReadinessError::TimedOut {
                        pid,
                        waited: window.waited(),
                        source,
                    })
                }
            }
        }
    };
    let result = tokio::select! {
        biased;
        result = ready => result,
        result = child.wait() => Err(match result {
            Ok(status) => ReadinessError::Exited(status),
            Err(error) => ReadinessError::Wait(error),
        }),
        result = tokio::signal::ctrl_c() => Err(match result {
            Ok(()) => ReadinessError::Cancelled,
            Err(error) => ReadinessError::CancelSignal(error),
        }),
    };
    child.stdin = control;
    child.stdout = output;
    match result {
        Ok(ready) => Ok(ready),
        Err(source) => {
            // Keep stdin in the child until this explicit cleanup: waiting for
            // process exit earlier would send EOF and shut the product down.
            let cleanup = if matches!(source, ReadinessError::Wait(_)) {
                super::force_reap(child).await
            } else {
                super::drain(child).await.map(|_| ())
            };
            let prefix = match &source {
                ReadinessError::InvalidNotification(byte) => Some(*byte),
                ReadinessError::PipeClosed(_)
                | ReadinessError::MissingPipe
                | ReadinessError::Discovery { .. }
                | ReadinessError::DeadlinePassed(_)
                | ReadinessError::TimedOut { .. }
                | ReadinessError::Exited(_)
                | ReadinessError::Wait(_)
                | ReadinessError::Cancelled
                | ReadinessError::CancelSignal(_) => None,
            };
            let diagnostic = super::feedback::startup(child, source.to_string(), prefix).await;
            Err(match cleanup {
                Ok(_) => StartupError::Refused { diagnostic, source },
                Err(cleanup) => StartupError::Cleanup {
                    diagnostic,
                    source,
                    cleanup,
                },
            })
        }
    }
}

#[cfg(test)]
mod tests;
