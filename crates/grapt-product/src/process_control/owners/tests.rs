//! What commands left running hold, and what gives it back.
use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;
type Left = Detached<(), std::io::Error>;

/// Leave a command running that ends only when it is stopped.
async fn leave(
    owners: &ShellOwners,
    session: &SessionId,
    call: &str,
    patience: Patience,
) -> Result<Left, Box<dyn std::error::Error>> {
    let (_sender, cancellation) = ToolCancellation::channel();
    let call = ToolCallId::new(call.to_owned()).ok_or("call")?;
    let started = owners
        .run_detachable(
            (session.clone(), call, None),
            cancellation,
            patience,
            std::future::ready(()),
            |mut control: ShellControl| async move {
                while control.cancellation.cancelled_by().is_none() {
                    if control.cancellation.changed().await.is_none() {
                        break;
                    }
                }
                Err::<(), _>(std::io::Error::other("stopped"))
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
    // Another Session has its own, and a foreground command still runs.
    let _other = leave(&owners, &two, "call_same", Patience::None).await?;
    left.push(leave(&owners, &one, "call_same", Patience::Foreground).await?);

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
