//! ACP connection shutdown owns and reaps only its embedded product.

use std::io::{self, IsTerminal};
use std::sync::Arc;

use crate::acp::{serve_acp_with_reconnect, ReconnectPolicy, Reconnector};
use crate::command::ConnectionChoice;
use crate::{serve_acp, ApiClient, CliLimits, CommandFailure, ExitClass, OutputMode};

use super::{
    bound_reap, connect_with, connection_client, diagnostic_exit, output_sink, ChildResidue,
};
use crate::host::Host;

async fn connect_acp(
    connection: ConnectionChoice,
    limits: CliLimits,
    host: &Host,
) -> Result<(ApiClient, Option<ReconnectPolicy>), CommandFailure> {
    match connection {
        ConnectionChoice::DefaultProfile => {
            let owner = connection_client::default_profile_detached(limits, host).await?;
            let discover: Reconnector = Arc::new(move || {
                Box::pin(async move {
                    connection_client::running_default_profile(limits)
                        .await?
                        .ok_or_else(|| {
                            CommandFailure::new(
                                ExitClass::Discovery,
                                "default profile service is not running".to_owned(),
                            )
                        })
                })
            });
            // Only restart on reconnect when the host can spawn a detached
            // `serve-service` owner; the fallback path owns an embedded child
            // that must only be reaped through `owner.take_embedded_child()`.
            let policy = if host.product_binary().is_some() {
                let host = host.clone();
                let ensure_running: Reconnector = Arc::new(move || {
                    let host = host.clone();
                    Box::pin(async move {
                        connection_client::default_profile_detached(limits, &host).await
                    })
                });
                ReconnectPolicy::with_restart(ensure_running, discover)
            } else {
                ReconnectPolicy::discover_only(discover)
            };
            Ok((owner, Some(policy)))
        }
        ConnectionChoice::Discover { service_root } => {
            let owner = connect_with(
                ConnectionChoice::Discover {
                    service_root: service_root.clone(),
                },
                limits,
                host,
            )
            .await?;
            let host = host.clone();
            let discover: Reconnector = Arc::new(move || {
                let host = host.clone();
                let service_root = service_root.clone();
                Box::pin(async move {
                    connect_with(ConnectionChoice::Discover { service_root }, limits, &host).await
                })
            });
            Ok((owner, Some(ReconnectPolicy::discover_only(discover))))
        }
        other => Ok((connect_with(other, limits, host).await?, None)),
    }
}

pub(super) async fn execute(connection: ConnectionChoice, limits: CliLimits, host: &Host) -> u8 {
    let mut sink = output_sink(OutputMode::Jsonl, limits);
    if io::stdin().is_terminal() {
        return diagnostic_exit(
            &mut sink,
            ExitClass::Usage,
            &"acp requires non-terminal JSONL stdin",
        );
    }
    let (owner, reconnect) = match connect_acp(connection, limits, host).await {
        Ok(connected) => connected,
        Err(error) => return diagnostic_exit(&mut sink, error.exit_class(), &error),
    };
    let result = match reconnect {
        Some(reconnect) => {
            serve_acp_with_reconnect(
                owner.without_child_ownership(),
                tokio::io::stdin(),
                tokio::io::stdout(),
                super::lossy_stderr::LossyStderr::stderr(),
                limits,
                Some(reconnect),
            )
            .await
        }
        None => {
            serve_acp(
                owner.without_child_ownership(),
                tokio::io::stdin(),
                tokio::io::stdout(),
                super::lossy_stderr::LossyStderr::stderr(),
                limits,
            )
            .await
        }
    };
    let cleanup = match owner.take_embedded_child().await {
        Some(child) => close_child(child).await,
        None => Ok(()),
    };
    match (result, cleanup) {
        (Ok(()), Ok(())) => ExitClass::Success.code(),
        (Err(error), Ok(())) => diagnostic_exit(&mut sink, ExitClass::Protocol, &error),
        (Ok(()), Err(error)) => diagnostic_exit(&mut sink, ExitClass::Child, &error),
        (Err(error), Err(cleanup)) => diagnostic_exit(
            &mut sink,
            ExitClass::Protocol,
            &format!("{error}; embedded product cleanup failed: {cleanup}"),
        ),
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum CloseChildError {
    #[error("embedded product exited during cleanup: {0}")]
    Exited(std::process::ExitStatus),
    #[error("embedded product required forced cleanup: {0}")]
    Forced(#[source] ChildResidue),
    #[error("{initial}; {reap}")]
    Unreaped {
        initial: ChildResidue,
        #[source]
        reap: ChildResidue,
    },
}

/// EOF asks the existing product lifetime owner to drain normally. If it
/// cannot finish within the cleanup bound, kill and reap this exact child.
pub(super) async fn close_child(mut child: tokio::process::Child) -> Result<(), CloseChildError> {
    let pid = child.id();
    drop(child.stdin.take());
    match bound_reap(pid, None, child.wait()).await {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(CloseChildError::Exited(status)),
        Err(initial) => {
            let kill_error = child.start_kill().err();
            match bound_reap(pid, kill_error, child.wait()).await {
                Ok(_) => Err(CloseChildError::Forced(initial)),
                Err(reap) => Err(CloseChildError::Unreaped { initial, reap }),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::close_child;
    use std::process::Stdio;
    #[cfg(unix)]
    use std::time::Duration;

    #[tokio::test]
    async fn graceful_cleanup_reaps_the_child_and_preserves_a_failed_exit() -> Result<(), String> {
        for code in [0, 7] {
            let (program, args) = if cfg!(windows) {
                ("cmd", vec!["/c".to_owned(), format!("exit {code}")])
            } else {
                ("sh", vec!["-c".to_owned(), format!("exit {code}")])
            };
            let child = tokio::process::Command::new(program)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .map_err(|error| error.to_string())?;
            let result = close_child(child).await;
            if code == 0 {
                result.map_err(|error| error.to_string())?;
            } else {
                let error = result
                    .err()
                    .map(|error| error.to_string())
                    .ok_or("a failed product exit was reported as clean")?;
                assert!(
                    error.contains("embedded product exited during cleanup"),
                    "{error}"
                );
                assert!(error.contains('7'), "failed exit status was lost: {error}");
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_child_ignoring_control_eof_is_killed_within_the_cleanup_bounds() -> Result<(), String>
    {
        let child = tokio::process::Command::new("sh")
            .args(["-c", "exec sleep 60"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| error.to_string())?;
        let result = tokio::time::timeout(Duration::from_secs(25), close_child(child))
            .await
            .map_err(|_| "a child ignoring EOF exceeded both cleanup bounds")?;
        let error = result
            .err()
            .ok_or("forced child cleanup was reported as graceful")?
            .to_string();
        assert!(error.contains("required forced cleanup"), "{error}");
        assert!(error.contains("10-second cleanup bound"), "{error}");
        Ok(())
    }
}
