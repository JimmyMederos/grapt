//! Local reader pressure is a store fact, not a binding fact: the owner stays
//! live and scans again once a reader frees.
use super::*;
use grapt_store::read_pool::READ_CAPACITY;

#[tokio::test]
async fn a_saturated_reader_pool_refuses_a_scan_without_dropping_the_binding() -> ResultTest {
    let dir = tempfile::tempdir()?;
    let store = EventStore::open(&dir.path().join("mail.db"), "reader-pressure")?;
    let inbox_owner = InboxGatewayOwner::start(store, GatewayConfig::default())?;
    let inbox = inbox_owner.handle();
    let rows = vec![input(
        &scope()?,
        &message("pressure", "original", MailAttention::Wake)?,
    )];
    let mut owner = notification_owner_on(inbox.clone(), rows).await?;
    let pool = inbox
        .exclusive(|inbox| inbox.store().read_pool())
        .await??
        .ok_or("a file store has a read pool")?;
    let held = (0..READ_CAPACITY)
        .map(|_| pool.checkout())
        .collect::<Result<Vec<_>, _>>()?;
    let session = "ses_reader_pressure".parse()?;
    let step = grapt_types::StepNumber::new(1).ok_or("step")?;

    let refused = owner
        .prepare_notifications(&session, step, notification_binding()?)
        .await;
    assert!(matches!(refused, Err(RemoteMailboxError::StoreUnavailable)));
    assert!(owner.is_live(), "reader pressure must not drop the binding");

    for lease in held {
        lease.finish()?;
    }
    let scan = owner
        .prepare_notifications(&session, step, notification_binding()?)
        .await?;
    assert_eq!(scan.batch.ok_or("batch")?.count(), 1);
    assert_eq!(owner.port.calls().first(), Some(&PortCall::Open));
    assert_eq!(
        owner
            .port
            .calls()
            .iter()
            .filter(|call| matches!(call, PortCall::Open))
            .count(),
        1,
        "the binding must not be reopened"
    );
    drop(inbox_owner.close().await?);
    Ok(())
}
