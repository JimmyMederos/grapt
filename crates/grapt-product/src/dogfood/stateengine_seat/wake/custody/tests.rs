//! Custody's bookkeeping alone: which notice a Session owes, and when it is
//! free again.
use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn notice(seq: u64) -> Notice {
    Notice {
        seq,
        id: format!("ev_{seq}"),
    }
}

#[tokio::test]
async fn an_older_refusal_never_stands_in_for_a_newer_owed_notice() -> TestResult {
    let custody = Arc::new(Custody::default());
    let (one, two): (SessionId, SessionId) = ("ses_one".parse()?, "ses_two".parse()?);
    let first = custody.claim(&one, &notice(1)).ok_or("claim")?;
    // A newer notice arrives while the first wake is live.
    assert!(custody.claim(&one, &notice(3)).is_none());
    let second = custody.claim(&two, &notice(2)).ok_or("claim")?;
    custody.finish(&one, &first.notice, Some(WakeError::StillPending));
    // The other Session's older refusal arrives after.
    custody.finish(
        &two,
        &second.notice,
        Some(WakeError::Unavailable("refused too".to_owned())),
    );
    let redrive = custody.redrive().await;
    assert_eq!(redrive.notice, notice(3));
    assert!(matches!(redrive.refused, Some(WakeError::StillPending)));
    Ok(())
}

#[test]
fn a_claim_dropped_unwatched_frees_its_session() -> TestResult {
    let custody = Arc::new(Custody::default());
    let session: SessionId = "ses_one".parse()?;
    drop(custody.claim(&session, &notice(1)).ok_or("claim")?);
    assert!(custody.claim(&session, &notice(2)).is_some());
    Ok(())
}
