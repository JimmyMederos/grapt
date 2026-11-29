use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// A holder that keeps its window until it is aborted.
fn idle(_lease: watch::Sender<Lease>) -> JoinHandle<()> {
    tokio::spawn(std::future::pending())
}

fn held(windows: &Windows, session: &SessionId) -> bool {
    windows
        .lock()
        .by_session
        .get(session)
        .is_some_and(|holder| !holder.task.is_finished())
}

#[tokio::test]
async fn a_failed_attach_never_releases_a_window_a_later_attach_installed() -> TestResult {
    let (windows, session) = (Windows::default(), "ses_window".parse::<SessionId>()?);
    let stale = windows.hold_with(&session, idle);
    windows.release(&session);
    let live = windows.hold_with(&session, idle);
    windows.release_claim(&session, stale.generation);
    assert!(windows.publish(&session, live.generation));
    Ok(())
}

#[tokio::test]
async fn an_attach_whose_window_was_closed_finds_nothing_to_publish() -> TestResult {
    let (windows, session) = (Windows::default(), "ses_window".parse::<SessionId>()?);
    let closed = windows.hold_with(&session, idle);
    windows.release(&session);
    let reattached = windows.hold_with(&session, idle);
    assert!(!windows.publish(&session, closed.generation));
    assert!(windows.publish(&session, reattached.generation));
    Ok(())
}

#[tokio::test]
async fn a_failed_attach_keeps_a_window_another_attach_shares() -> TestResult {
    let (windows, session) = (Windows::default(), "ses_window".parse::<SessionId>()?);
    let (first, second) = (
        windows.hold_with(&session, idle),
        windows.hold_with(&session, idle),
    );
    assert_eq!(first.generation, second.generation);
    windows.release_claim(&session, first.generation);
    assert!(
        held(&windows, &session),
        "released while another attach waited"
    );
    windows.release_claim(&session, second.generation);
    assert!(!held(&windows, &session), "kept after every attach failed");
    let (first, second) = (
        windows.hold_with(&session, idle),
        windows.hold_with(&session, idle),
    );
    assert!(windows.publish(&session, second.generation));
    windows.release_claim(&session, first.generation);
    assert!(
        held(&windows, &session),
        "released under a published Session"
    );
    Ok(())
}
