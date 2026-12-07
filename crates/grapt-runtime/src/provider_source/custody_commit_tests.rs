//! Receipt custody outlives a Step terminal's COMMIT on the store's own writer
//! thread, even when the caller stops waiting first.
use std::sync::mpsc;

use grapt_session::inbox::InboxGatewayOwner;
use grapt_store::commit_executor::CommitExecutor;
use grapt_store::gateway::GatewayConfig;

use super::*;

/// Holds the first commit until the witness releases it; later commits pass.
#[derive(Debug)]
pub(super) struct CommitGate {
    once: Mutex<Option<(mpsc::SyncSender<()>, mpsc::Receiver<()>)>>,
}

impl CommitGate {
    /// Signal `entered` at the first commit, then wait for `release`.
    pub(super) fn holding_first(
        entered: mpsc::SyncSender<()>,
        release: mpsc::Receiver<()>,
    ) -> Self {
        Self {
            once: Mutex::new(Some((entered, release))),
        }
    }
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
async fn a_dropped_terminal_caller_keeps_receipt_custody_until_commit() {
    let session: SessionId = match "ses_custody_commit".parse() {
        Ok(session) => session,
        Err(error) => panic!("session id must parse: {error}"),
    };
    let aggregate = AggregateId::Session(session.clone());
    let mut store = match EventStore::open_in_memory() {
        Ok(store) => store,
        Err(error) => panic!("in-memory store must open: {error}"),
    };
    let writer = match store
        .elect_writer(&aggregate)
        .and_then(|_| store.fencing_token(&aggregate))
    {
        Ok(writer) => writer,
        Err(error) => panic!("the Session writer must elect: {error}"),
    };
    let gateway = match InboxGatewayOwner::start(store, GatewayConfig::default()) {
        Ok(gateway) => gateway,
        Err(error) => panic!("the inbox gateway must start: {error}"),
    };
    let (entered, entered_rx) = mpsc::sync_channel(1);
    let (release, release_rx) = mpsc::sync_channel(1);
    let gate = Arc::new(CommitGate::holding_first(entered, release_rx));
    let installed = Arc::clone(&gate) as Arc<dyn CommitExecutor>;
    if let Err(error) = gateway
        .handle()
        .exclusive(move |inbox| inbox.store_mut().install_commit_executor(installed))
        .await
    {
        panic!("the commit gate must install: {error}");
    }

    let receipts = ProviderReceiptSettlement {
        ledger: AttemptCustodyLedger::new(),
        ceiling: ceiling(),
    };
    let custody = Arc::downgrade(&receipts.ledger.entries);
    let Some(step) = StepNumber::new(1) else {
        panic!("Step 1 must be positive")
    };
    let terminal: EventId = match "evt_custody_commit".parse() {
        Ok(id) => id,
        Err(error) => panic!("event id must parse: {error}"),
    };
    let context = StepSettlementContext::new(
        session,
        step,
        terminal,
        TestClock.now_ms(),
        writer,
        Arc::new(TestEventIds),
        Arc::new(SettlementClock),
    );
    let mut owner = StepSettlementOwner::new(RecordingOwner::new(), gateway.handle(), context)
        .with_receipts(Some(receipts));
    let caller = tokio::spawn(async move {
        crate::AttemptOwner::commit(
            &mut owner,
            DurableFact::StepEnded {
                finish: FinishReason::Stop,
            },
        )
        .await
    });
    match tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(10)))
        .await
    {
        Ok(Ok(())) => {}
        other => panic!("the terminal never reached COMMIT: {other:?}"),
    }
    caller.abort();
    match caller.await {
        Err(error) if error.is_cancelled() => {}
        other => panic!("the caller must still be waiting on COMMIT: {other:?}"),
    }
    assert!(
        custody.upgrade().is_some(),
        "receipt custody was released before the terminal's COMMIT"
    );

    let _released = release.send(());
    if let Err(error) = gateway.close().await {
        panic!("the gateway must close cleanly: {error}");
    }
    assert!(
        custody.upgrade().is_none(),
        "receipt custody must go once the commit has answered"
    );
}
