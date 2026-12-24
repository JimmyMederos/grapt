//! What commands left running hold, and what gives it back.
use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;
type Left = Detached<(), std::io::Error>;

/// Leave a command running that ends only when it is stopped, or once it is
/// told that no place in the background is left for it.
async fn leave(
    owners: &ShellOwners,
    session: &SessionId,
    call: &str,
    patience: Patience,
) -> Result<Left, Box<dyn std::error::Error>> {
    let (_sender, cancellation) = ToolCancellation::channel();
    let call = ToolCallId::new(call.to_owned()).ok_or("call")?;
    let no_place = Arc::new(tokio::sync::Notify::new());
    let called_in = Arc::clone(&no_place);
    let started = owners
        .run_detachable(
            (session.clone(), call, None),
            cancellation,
            patience,
            (std::future::ready(()), || no_place.notify_one()),
            |mut control: ShellControl| async move {
                let how = tokio::select! {
                    _ = control.cancellation.changed() => "stopped",
                    () = called_in.notified() => "timed out",
                };
                Err::<(), _>(std::io::Error::other(how))
            },
        )
        .await?;
    match started {
        Attended::Detached(left) => Ok(left),
        Attended::Ended(()) => Err("the command ended with its call".into()),
    }
}

#[tokio::test]
async fn a_session_starts_only_so_many_commands_in_the_background() -> TestResult {
    let owners = ShellOwners::default();
    let (one, two): (SessionId, SessionId) = ("ses_one".parse()?, "ses_two".parse()?);
    let mut left = Vec::new();
    for _ in 0..SESSION_DETACHED {
        // The call returned, so its id is free for the next one.
        left.push(leave(&owners, &one, "call_same", Patience::None).await?);
    }
    let refused = leave(&owners, &one, "call_same", Patience::None).await;
    let refused = refused.err().ok_or("an extra command was started")?;
    assert!(refused.to_string().contains("end your turn"), "{refused}");
    // Another Session has its own.
    let _other = leave(&owners, &two, "call_same", Patience::None).await?;

    // Giving a command up stops it and returns its place.
    drop(left);
    tokio::time::timeout(Duration::from_secs(5), async {
        while owners.command_running(&one) {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let _again = leave(&owners, &one, "call_same", Patience::None).await?;
    Ok(())
}

/// A foreground command still runs while the background is full, and is told
/// to end at its limit instead of joining it: the ones that were handed off
/// before it count like those started there.
#[tokio::test]
async fn a_foreground_command_is_not_handed_off_to_a_full_background() -> TestResult {
    let owners = ShellOwners::default();
    let mut left = Vec::new();
    for session in 0..GLOBAL_DETACHED / SESSION_DETACHED {
        let session: SessionId = format!("ses_{session}").parse()?;
        for call in 0..SESSION_DETACHED {
            let patience = match call % 2 {
                0 => Patience::Foreground,
                _ => Patience::None,
            };
            left.push(leave(&owners, &session, "call_same", patience).await?);
        }
        for (patience, expected) in [
            (Patience::Foreground, "timed out"),
            (Patience::None, "end your turn"),
        ] {
            let refused = leave(&owners, &session, "call_same", patience).await;
            let refused = refused.err().ok_or("a full Session took another")?;
            assert!(refused.to_string().contains(expected), "{refused}");
        }
    }
    // No Session has a place now, not even one with nothing running.
    let (other, first): (SessionId, SessionId) = ("ses_other".parse()?, "ses_0".parse()?);
    let refused = leave(&owners, &other, "call_same", Patience::Foreground).await;
    let refused = refused.err().ok_or("a full server took another")?;
    assert!(refused.to_string().contains("timed out"), "{refused}");
    owners.stop_detached(Some(&first)).await?;
    let _other = leave(&owners, &other, "call_same", Patience::Foreground).await?;
    Ok(())
}

/// A stopped command may take long to end. Its call's limit then passes, and
/// it is waited for all the same: it is never left running.
#[tokio::test]
async fn a_cancelled_command_is_never_handed_off() -> TestResult {
    let owners = ShellOwners::default();
    let session: SessionId = "ses_one".parse()?;
    let call = ToolCallId::new("call_one".to_owned()).ok_or("call")?;
    let (cancel, cancellation) = ToolCancellation::channel();
    let [stopping, limit, ended] = [(); 3].map(|()| Arc::new(tokio::sync::Notify::new()));
    let (work_stopping, work_ended) = (Arc::clone(&stopping), Arc::clone(&ended));
    let run = owners.run_detachable(
        (session.clone(), call, None),
        cancellation,
        Patience::Foreground,
        (limit.notified(), || {
            panic!("a stopped command was called in")
        }),
        |mut control: ShellControl| async move {
            let _ = control.cancellation.changed().await;
            work_stopping.notify_one();
            work_ended.notified().await;
            Err::<(), _>(std::io::Error::other("stopped"))
        },
    );
    tokio::pin!(run);
    let early = tokio::time::timeout(Duration::from_millis(200), async {
        tokio::join!(&mut run, async {
            cancel.send_replace(Some(InterruptionSource::User));
            stopping.notified().await;
            limit.notify_one();
        })
        .0
    });
    assert!(early.await.is_err(), "the call left before its command");
    ended.notify_one();
    match run.await {
        Err(ShellRunError::Work(error)) => assert_eq!(error.to_string(), "stopped"),
        Err(error) => return Err(error.into()),
        Ok(_) => return Err("a stopped command was handed off".into()),
    }
    assert!(!owners.command_running(&session));
    Ok(())
}

#[tokio::test]
async fn stopping_background_commands_leaves_other_sessions_theirs() -> TestResult {
    let owners = ShellOwners::default();
    let (one, two): (SessionId, SessionId) = ("ses_one".parse()?, "ses_two".parse()?);
    let stopped = leave(&owners, &one, "call_one", Patience::Foreground).await?;
    let kept = leave(&owners, &two, "call_two", Patience::None).await?;
    owners.stop_detached(Some(&one)).await?;
    assert!(!owners.command_running(&one) && owners.command_running(&two));
    assert!(stopped.ended().await.is_err());
    owners.stop_detached(None).await?;
    assert!(!owners.command_running(&two));
    assert!(kept.ended().await.is_err());
    Ok(())
}
