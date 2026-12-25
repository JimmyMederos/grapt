//! A real writer can outlive the reaped command and keep either pipe open.
use super::*;
use crate::process_control::{ShellOwners, ShellRunError, SESSION_RESOURCES};
use grapt_types::{SessionId, ToolCallId};
use tokio::process::{Child, Command};

type TestError = Box<dyn std::error::Error + Send + Sync>;

async fn held_writer(
    owners: Arc<ShellOwners>,
    session: SessionId,
    call: ToolCallId,
    script: &str,
) -> Result<(Child, ShellCleanup), TestError> {
    // Keep the writer outside the reaped tree independently of host cgroup support.
    // Closing stdin lets it finish. kill_on_drop also covers failed assertions.
    let mut writer = Command::new("sh")
        .args(["-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let stdout = writer.stdout.take().ok_or("stdout")?;
    let stderr = writer.stderr.take().ok_or("stderr")?;
    let (send, receipt) = tokio::sync::oneshot::channel();
    let work = owners.run(session, Some(call), None, None, move |control| async move {
        control.cleanup.started();
        let _ = send.send(control.cleanup.clone());
        let waited = std::future::ready(ShellWait {
            limit_ms: 1000,
            exit: Some(Ok(std::process::ExitStatus::default())),
            cleanup: Ok(()),
            cancelled: false,
            receipt: control.cleanup,
        });
        collect_shell(stdout, stderr, waited, (&[], None), Vec::new(), || None).await
    });
    let failure = tokio::time::timeout(SHELL_DRAIN_GRACE + Duration::from_secs(3), work)
        .await?
        .err()
        .ok_or("open pipe reported success")?;
    assert!(
        failure.to_string().contains("output collection stopped"),
        "{failure}"
    );
    assert!(writer.try_wait()?.is_none());
    Ok((writer, receipt.await?))
}

/// The Session is told by a result it reads. A command that was stopped, or
/// whose exit was lost, leaves that to the next one.
#[tokio::test]
async fn only_a_delivered_result_uses_up_the_containment_notice() -> Result<(), TestError> {
    use crate::process_control::disclosure::{unsaid, ToldSessions};
    let reader = Reader::new(&Arc::new(ToldSessions::default()), &"ses_told".parse()?);
    let group = processkit::Mechanism::ProcessGroup;
    let ok = || Some(Ok(std::process::ExitStatus::default()));
    let lost = || Some(Err(std::io::Error::other("lost").into()));
    let mut said = Vec::new();
    for (cancelled, exit) in [
        (true, ok()),
        (true, None),
        (false, lost()),
        (false, None),
        (false, ok()),
    ] {
        let waited = std::future::ready(ShellWait {
            limit_ms: 1000,
            exit,
            cleanup: Ok(()),
            cancelled,
            receipt: ShellCleanup::default(),
        });
        let (stdout, stderr) = (tokio::io::empty(), tokio::io::empty());
        let unsaid = || unsaid(group, Some(&reader));
        let ended = collect_shell(stdout, stderr, waited, (&[], None), Vec::new(), unsaid).await;
        said.push(match &ended {
            Ok(outcome) => outcome.notices.len(),
            Err(failure) => failure.timed_out().map_or(0, |(notices, _)| notices.len()),
        });
        if cancelled {
            assert!(ended.is_err_and(|failure| !failure.to_string().contains("cgroup")));
        }
    }
    // The command that ran out of time is the first whose end is read.
    assert_eq!(said, [0, 0, 0, 1, 0]);
    Ok(())
}

#[tokio::test]
async fn drain_timeout_reserves_the_call_until_the_last_pipe_closes() -> Result<(), TestError> {
    let owners = Arc::new(ShellOwners::default());
    let session: SessionId = "ses_held_pipe".parse()?;
    let call = ToolCallId::new("call_held").ok_or("call")?;
    let (mut writer, receipt) = held_writer(
        owners.clone(),
        session.clone(),
        call.clone(),
        "exec 1>&-; read line; printf done >&2",
    )
    .await?;
    assert!(receipt.result().is_err());
    let retry = || {
        owners.run(session.clone(), Some(call.clone()), None, None, |_| async {
            Ok::<_, std::io::Error>(())
        })
    };
    assert!(matches!(retry().await, Err(ShellRunError::DuplicateOwner)));
    assert!(writer.wait().await?.success());
    tokio::time::timeout(Duration::from_secs(3), async {
        while receipt.result().is_err() {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    retry().await?;
    Ok(())
}

#[tokio::test]
async fn drain_timeout_releases_all_eight_slots_after_writers_exit() -> Result<(), TestError> {
    let owners = Arc::new(ShellOwners::default());
    let session: SessionId = "ses_held_writers".parse()?;
    let mut runs = tokio::task::JoinSet::new();
    for index in 0..SESSION_RESOURCES {
        runs.spawn(held_writer(
            owners.clone(),
            session.clone(),
            ToolCallId::new(format!("call_{index}")).ok_or("call")?,
            "read line; dd if=/dev/zero bs=65536 count=32 2>/dev/null",
        ));
    }
    let mut writers = Vec::new();
    while let Some(result) = runs.join_next().await {
        writers.push(result??);
    }
    let healthy = || {
        owners.run_helper_owned(session.clone(), |control| async move {
            integration::run(
                std::env::temp_dir(),
                vec!["/bin/echo".into(), "healthy".into()],
                control,
            )
            .await
        })
    };
    assert!(matches!(healthy().await, Err(ShellRunError::ResourceLimit)));
    tokio::time::timeout(Duration::from_secs(10), async {
        for (writer, receipt) in &mut writers {
            assert!(writer.wait().await?.success());
            while receipt.result().is_err() {
                tokio::task::yield_now().await;
            }
        }
        Ok::<_, TestError>(())
    })
    .await??;
    assert_eq!(healthy().await?, b"healthy\n");
    owners.stop(&session).await?;
    Ok(())
}

#[tokio::test]
async fn drain_timeout_session_stop_cancels_without_claiming_eof() -> Result<(), TestError> {
    let owners = Arc::new(ShellOwners::default());
    let session: SessionId = "ses_drain_stop".parse()?;
    let (_writer, receipt) = held_writer(
        owners.clone(),
        session.clone(),
        ToolCallId::new("call_stop").ok_or("call")?,
        "read line",
    )
    .await?;
    let stopped = tokio::time::timeout(Duration::from_secs(2), owners.stop(&session)).await?;
    assert!(stopped.is_err());
    assert!(
        matches!(receipt.result(), Err(error) if matches!(*error, ShellCleanupError::OutputDrainTimeout))
    );
    Ok(())
}
