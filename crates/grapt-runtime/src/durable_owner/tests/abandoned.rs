//! An owner whose write has an unknown outcome refuses to go on, so a retry
//! cannot repeat a write that committed anyway.
use super::*;
use grapt_inbox::InboxGatewayOwner;
use grapt_store::commit_executor::CommitExecutor;
use grapt_store::gateway::GatewayConfig;
use std::sync::mpsc;
use std::time::Duration;

/// Holds the first commit until the witness releases it; later commits pass.
#[derive(Debug)]
struct CommitGate {
    once: Mutex<Option<(mpsc::SyncSender<()>, mpsc::Receiver<()>)>>,
}

impl CommitExecutor for CommitGate {
    fn execute(&self, work: &mut dyn FnMut()) {
        let gate = self.once.lock().ok().and_then(|mut once| once.take());
        if let Some((entered, release)) = gate {
            let _entered = entered.send(());
            let _released = release.recv();
        }
        work();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_abandoned_opening_refuses_a_retry_instead_of_opening_twice(
) -> Result<(), Box<dyn std::error::Error>> {
    let scratch = Scratch::new("abandoned-opening");
    let gateway =
        InboxGatewayOwner::start(EventStore::open_in_memory()?, GatewayConfig::default())?;
    let mut owner = DurableAttemptOwner::elect_owned(
        gateway.handle(),
        scratch.artifacts(),
        Arc::new(FrozenClock),
        Arc::new(CountingIds::default()),
        RecordingSink::default(),
        session(),
        step(1),
        None,
    )
    .await?;
    let (entered, entered_rx) = mpsc::sync_channel(1);
    let (release, release_rx) = mpsc::sync_channel(1);
    let gate = Arc::new(CommitGate {
        once: Mutex::new(Some((entered, release_rx))),
    }) as Arc<dyn CommitExecutor>;
    gateway
        .handle()
        .exclusive(move |inbox| inbox.store_mut().install_commit_executor(gate))
        .await?;

    {
        let opening = owner.commit(started("pat_abandoned"));
        tokio::pin!(opening);
        let reached =
            tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(10)));
        tokio::select! {
            answered = &mut opening => panic!("the opening answered inside its COMMIT: {answered:?}"),
            reached = reached => reached??,
        }
    }
    release.send(())?;

    let retried = owner.commit(started("pat_abandoned")).await;
    assert!(retried.is_err(), "an abandoned owner must refuse a retry");
    let openings: i64 = gateway
        .handle()
        .read_store(|store| {
            store.connection().query_row(
                "SELECT COUNT(*) FROM event WHERE type LIKE 'session.assistant-message.opened.%'",
                [],
                |row| row.get(0),
            )
        })
        .await??;
    assert_eq!(openings, 1, "the abandoned opening committed exactly once");
    drop(owner);
    gateway.close().await?;
    Ok(())
}

/// Runs the first commit, then panics: the write is durable, and its answer
/// cannot say so.
#[derive(Debug)]
struct PanicAfterCommit(std::sync::atomic::AtomicBool);

impl CommitExecutor for PanicAfterCommit {
    fn execute(&self, work: &mut dyn FnMut()) {
        work();
        if self.0.swap(false, Ordering::SeqCst) {
            panic!("injected panic after COMMIT");
        }
    }
}

#[tokio::test]
async fn a_write_with_an_unknown_outcome_leaves_the_owner_spent(
) -> Result<(), Box<dyn std::error::Error>> {
    let scratch = Scratch::new("unknown-opening");
    let store = store();
    let (clock, ids) = (FrozenClock, CountingIds::default());
    let mut owner = DurableAttemptOwner::elect(
        grapt_inbox::InboxGateway::shared(Arc::clone(&store)),
        scratch.artifacts(),
        &clock,
        &ids,
        RecordingSink::default(),
        session(),
        step(1),
        None,
    )
    .await?;
    let fault = Arc::new(PanicAfterCommit(std::sync::atomic::AtomicBool::new(true)));
    store
        .lock()
        .map_err(|_| "store lock poisoned")?
        .store_mut()
        .install_commit_executor(fault);
    assert!(owner.commit(started("pat_unknown")).await.is_err());
    let retried = owner.commit(started("pat_unknown")).await;
    assert!(
        retried.is_err(),
        "an owner with an unknown write must refuse"
    );
    let openings = rows(&store)
        .iter()
        .filter(|(_, kind, _)| kind.starts_with("session.assistant-message.opened."))
        .count();
    assert_eq!(openings, 1);
    Ok(())
}
