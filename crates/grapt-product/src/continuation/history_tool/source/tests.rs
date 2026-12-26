use super::{history_snapshot, HistoryPageError};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::gateway::GatewayError;
use grapt_store::read_pool::{READ_CAPACITY, READ_WAIT};
use grapt_store::{EventStore, SystemClock};
use std::future::{poll_fn, Future};
use std::sync::{mpsc, Arc};
use std::task::Poll;
use std::time::Duration;
use tokio::sync::oneshot;

#[tokio::test]
async fn history_tool_reports_busy_without_waiting_for_the_shared_writer(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let store = EventStore::open(&root.path().join("events.db"), "history-test")?;
    let pool = store.read_pool()?.ok_or("file store has no read pool")?;
    let leases = (0..READ_CAPACITY)
        .map(|_| pool.checkout())
        .collect::<Result<Vec<_>, _>>()?;
    let artifacts = FilesystemArtifactStore::open(
        root.path().join("artifacts"),
        b"history-test".to_vec(),
        Box::new(SystemClock),
    )?;
    let fixture = crate::application::test_gateway::TestGateway::start(store)?;
    let gateway = fixture.gateway();
    let holder = gateway.clone();
    let (lock_writer, lock_request) = mpsc::channel();
    let (started, writer_locked) = oneshot::channel();
    let (release, writer_release) = mpsc::channel();
    let watchdog = READ_WAIT + Duration::from_secs(3);
    let writer = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let _leases = leases;
        lock_request
            .recv_timeout(watchdog)
            .map_err(|e| e.to_string())?;
        // The writer thread itself is held until released.
        holder
            .exclusive_blocking(move |_inbox| -> Result<(), String> {
                started.send(()).map_err(|_| "history caller left")?;
                writer_release
                    .recv_timeout(watchdog)
                    .map_err(|e| e.to_string())
            })
            .map_err(|e| e.to_string())?
    });
    let mut history = std::pin::pin!(history_snapshot(
        &gateway,
        Arc::new(artifacts),
        crate::application::tool_seam::HistorySnapshotRequest {
            session: "ses_history".parse()?,
            call: None,
            artifact: None,
            cursor: None,
            offset: None,
            limit: None,
        },
    ));
    // Let history capture the pool before placing the writer behind a lock.
    assert!(poll_fn(|cx| Poll::Ready(history.as_mut().poll(cx).is_pending())).await);
    lock_writer.send(())?;
    writer_locked.await?;
    tokio::select! {
        biased;
        () = tokio::time::sleep(Duration::from_millis(20)) => {}
        result = history.as_mut() => panic!("reader did not wait for capacity: {result:?}"),
    }
    let answer = history.await;
    assert!(matches!(
        &answer,
        Err(HistoryPageError::GatewayFailed(GatewayError::Busy))
    ));
    assert_eq!(
        answer.map_err(String::from),
        Err(GatewayError::Busy.to_string())
    );
    release.send(())?;
    writer.await??;
    Ok(())
}
