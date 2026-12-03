//! The inbox through the store gateway: concurrent admissions and pooled
//! reads, refused writes, resume authority durability, and close.
use grapt_inbox::{AdmitRequest, Inbox, InboxGateway, InboxGatewayOwner, InboxProjector};
use grapt_store::gateway::{GatewayConfig, GatewayError, WriteFailure};
use grapt_store::{AggregateId, AppendInput, EventStore, FencedWriter};
use grapt_types::{DeliveryMode, EventId, EventVersion, MessageId, SessionId};
use serde_json::json;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn started(dir: &Path) -> Result<(InboxGatewayOwner, SessionId), Box<dyn std::error::Error>> {
    let session: SessionId = "ses_gateway".parse()?;
    let mut store = EventStore::open(&dir.join("inbox.db"), "inbox-gateway-test")?;
    store.elect_writer(&AggregateId::Session(session.clone()))?;
    Ok((
        InboxGatewayOwner::start(store, GatewayConfig::default())?,
        session,
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_admissions_and_pooled_reads_finish_and_survive_close() -> TestResult {
    let scratch = tempfile::tempdir()?;
    let (owner, session) = started(scratch.path())?;
    let mut tasks = tokio::task::JoinSet::new();
    for n in 0..32 {
        let gateway = owner.handle();
        let admitted = session.clone();
        tasks.spawn(async move {
            let event: EventId = format!("evt_gw{n}").parse()?;
            let input: MessageId = format!("msg_gw{n}").parse()?;
            gateway
                .exclusive(move |inbox| {
                    inbox.admit(AdmitRequest {
                        event_id: &event,
                        session: &admitted,
                        input: &input,
                        text: "queued",
                        delivery: DeliveryMode::Queue,
                        resume: false,
                        created_ms: 1_786_060_800_000,
                    })
                })
                .await??;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        });
        let gateway = owner.handle();
        let read = session.clone();
        tasks.spawn(async move {
            gateway
                .read(move |inbox| inbox.pending_inputs(&read))
                .await??;
            Ok(())
        });
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(joined) = tasks.join_next().await {
            joined?.map_err(|e| e.to_string())?;
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    })
    .await??;
    let read = session.clone();
    let through_gateway = owner
        .handle()
        .read(move |inbox| inbox.pending_inputs(&read))
        .await??;
    assert_eq!(through_gateway.len(), 32);

    // Read back from outside the writer: the owned inbox sees the same rows.
    let reopened = Inbox::new(owner.close().await?)?;
    assert_eq!(reopened.pending_inputs(&session)?, through_gateway);
    Ok(())
}

/// Tells the append failing apart from the deliberate refusal after it.
#[derive(Debug)]
enum Probe {
    Append(String),
    RefusedAfterStaging { staged: i64 },
}

impl std::fmt::Display for Probe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Append(error) => write!(f, "the append failed: {error}"),
            Self::RefusedAfterStaging { staged } => write!(f, "refused after staging {staged}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_write_rolls_back_and_close_refuses_handles() -> TestResult {
    let scratch = tempfile::tempdir()?;
    let (owner, session) = started(scratch.path())?;
    let gateway = owner.handle();
    let aggregate = AggregateId::Session(session.clone());
    let token_for = aggregate.clone();
    let writer = gateway
        .exclusive(move |inbox| inbox.store().fencing_token(&token_for))
        .await??;
    let event: EventId = "evt_refused".parse()?;
    let data = json!({
        "sessionID": session.as_str(),
        "inputID": "msg_refused",
        "input": { "type": "user", "data": { "text": "x" }, "delivery": "queue" },
    });
    let refused = gateway
        .write_full(move |tx| {
            let version = EventVersion::new(1).ok_or(Probe::Append("version".into()))?;
            let input = AppendInput {
                id: &event,
                aggregate,
                writer,
                kind_name: "session.input.admitted",
                version,
                created_ms: 1_786_060_800_000,
                data: &data,
            };
            EventStore::append_within(tx, input, &mut [&mut InboxProjector])
                .map_err(|e| Probe::Append(e.to_string()))?;
            let staged = tx
                .query_row("SELECT count(*) FROM session_pending", [], |row| row.get(0))
                .map_err(|e| Probe::Append(e.to_string()))?;
            Err::<(), _>(Probe::RefusedAfterStaging { staged })
        })
        .await;
    assert!(
        matches!(
            refused,
            Err(WriteFailure::Refused(Probe::RefusedAfterStaging {
                staged: 1
            }))
        ),
        "{}",
        match &refused {
            Ok(_) => "the write committed".to_owned(),
            Err(failure) => failure.to_string(),
        }
    );
    let read = session.clone();
    assert!(gateway
        .read(move |inbox| inbox.pending_inputs(&read))
        .await??
        .is_empty());

    let read = session.clone();
    assert!(gateway
        .exclusive_blocking(move |inbox| inbox.pending_inputs(&read))??
        .is_empty());
    let store = owner.close().await?;
    let after = gateway
        .exclusive(|inbox| inbox.store().held_writers())
        .await;
    assert!(matches!(after, Err(GatewayError::Closed)), "{after:?}");
    assert!(matches!(
        gateway.exclusive_blocking(|_| ()),
        Err(GatewayError::Closed)
    ));
    assert!(Inbox::new(store)?.pending_inputs(&session)?.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resume_binding_commits_only_under_full_durability() -> TestResult {
    let scratch = tempfile::tempdir()?;
    let (owner, session) = started(scratch.path())?;
    let gateway = owner.handle();
    let aggregate = AggregateId::Session(session.clone());
    let writer = gateway
        .exclusive(move |inbox| inbox.store().fencing_token(&aggregate))
        .await??;
    let input: MessageId = "msg_resume".parse()?;
    let register = |session: SessionId, input: MessageId| {
        move |tx: &grapt_store::GovernedTransaction<'_>| {
            Inbox::register_resume_input_within(tx, writer, &session, &input, 7)
        }
    };
    let normal = gateway
        .write_normal(register(session.clone(), input.clone()))
        .await;
    assert!(
        matches!(normal, Err(WriteFailure::Refused(_))),
        "{normal:?}"
    );
    assert_eq!(resume_origin(&gateway, &session, &input).await?, None);

    gateway
        .write_full(register(session.clone(), input.clone()))
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(resume_origin(&gateway, &session, &input).await?, Some(7));
    owner.close().await?;
    Ok(())
}

async fn resume_origin(
    gateway: &InboxGateway,
    session: &SessionId,
    input: &MessageId,
) -> Result<Option<u64>, Box<dyn std::error::Error>> {
    let (session, input) = (session.clone(), input.clone());
    let origin = gateway
        .exclusive(move |inbox| {
            Inbox::resume_input_origin(inbox.store().connection(), &session, input.as_str())
        })
        .await??;
    Ok(origin)
}

type SharedInbox = Arc<Mutex<Inbox>>;

async fn shared_backend(
) -> Result<(SharedInbox, InboxGateway, SessionId, FencedWriter), Box<dyn std::error::Error>> {
    let session: SessionId = "ses_shared".parse()?;
    let mut store = EventStore::open_in_memory()?;
    store.elect_writer(&AggregateId::Session(session.clone()))?;
    let shared = Arc::new(Mutex::new(Inbox::new(store)?));
    let gateway = InboxGateway::shared(Arc::clone(&shared));
    let aggregate = AggregateId::Session(session.clone());
    let writer = gateway
        .exclusive(move |inbox| inbox.store().fencing_token(&aggregate))
        .await??;
    Ok((shared, gateway, session, writer))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_shared_backend_refuses_normal_resume_bindings_and_commits_full() -> TestResult {
    let (shared, gateway, session, writer) = shared_backend().await?;
    let input: MessageId = "msg_shared".parse()?;
    let register = |session: SessionId, input: MessageId| {
        move |tx: &grapt_store::GovernedTransaction<'_>| {
            Inbox::register_resume_input_within(tx, writer, &session, &input, 3)
        }
    };
    let normal = gateway
        .write_normal(register(session.clone(), input.clone()))
        .await;
    assert!(
        matches!(normal, Err(WriteFailure::Refused(_))),
        "{normal:?}"
    );
    assert_eq!(resume_origin(&gateway, &session, &input).await?, None);

    gateway
        .write_full(register(session.clone(), input.clone()))
        .await
        .map_err(|e| e.to_string())?;
    // Read back through the mutex itself, outside the gateway.
    let inbox = shared.lock().map_err(|e| e.to_string())?;
    let origin = Inbox::resume_input_origin(inbox.store().connection(), &session, input.as_str())?;
    assert_eq!(origin, Some(3));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shared_write_that_ends_its_own_transaction_is_unknown_not_refused() -> TestResult {
    let (_shared, gateway, session, writer) = shared_backend().await?;
    let input: MessageId = "msg_escaped".parse()?;
    let (bound, escaped) = (session.clone(), input.clone());
    let answer = gateway
        .write_full(move |tx| {
            Inbox::register_resume_input_within(tx, writer, &bound, &escaped, 5)
                .map_err(|e| e.to_string())?;
            tx.execute_batch("COMMIT; BEGIN")
                .map_err(|e| e.to_string())?;
            Err::<(), String>("refused after committing".into())
        })
        .await;
    assert!(
        matches!(
            answer,
            Err(WriteFailure::Gateway(GatewayError::OutcomeUnknown))
        ),
        "{answer:?}"
    );
    // The escaped COMMIT did land, which is why Refused would be a lie.
    assert_eq!(resume_origin(&gateway, &session, &input).await?, Some(5));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_work_that_leaves_a_transaction_open_hands_on_a_clean_connection() -> TestResult {
    let (shared, gateway, _session, _writer) = shared_backend().await?;
    let left = gateway
        .exclusive(|inbox| inbox.store().connection().execute_batch("BEGIN"))
        .await;
    assert!(matches!(left, Err(GatewayError::LeftOpen)), "{left:?}");
    let panicked = gateway
        .exclusive(|inbox| {
            if inbox.store().connection().execute_batch("BEGIN").is_ok() {
                panic!("mid-transaction");
            }
        })
        .await;
    assert!(
        matches!(panicked, Err(GatewayError::ExclusivePanicked)),
        "{panicked:?}"
    );
    // Checked outside the gateway: the mutex was not poisoned and the
    // connection is back in autocommit.
    let inbox = shared.lock().map_err(|e| e.to_string())?;
    assert!(inbox.store().connection().is_autocommit());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shared_read_waiting_for_a_reader_does_not_hold_the_inbox() -> TestResult {
    let scratch = tempfile::tempdir()?;
    let store = EventStore::open(&scratch.path().join("inbox.db"), "inbox-gateway-test")?;
    let shared = Arc::new(Mutex::new(Inbox::new(store)?));
    let gateway = InboxGateway::shared(Arc::clone(&shared));
    let pool = shared
        .lock()
        .map_err(|e| e.to_string())?
        .store()
        .read_pool()?
        .ok_or("a file store has a reader pool")?;
    let mut held = Vec::new();
    for _ in 0..grapt_store::read_pool::READ_CAPACITY {
        held.push(pool.checkout()?);
    }
    let reading = gateway.clone();
    let read = tokio::spawn(async move { reading.read_store(|_| ()).await });
    // Let the read reach its wait for a reader before the writer asks.
    tokio::time::sleep(Duration::from_millis(200)).await;
    // Measured, not raced: a held inbox blocks this thread synchronously.
    let asked = tokio::time::Instant::now();
    gateway.exclusive(|_| ()).await?;
    let waited = asked.elapsed();
    assert!(
        waited < Duration::from_secs(2),
        "the inbox was held while a read waited for a reader: {waited:?}"
    );
    for lease in held {
        lease.finish()?;
    }
    read.await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shared_read_follows_a_replaced_store() -> TestResult {
    let shared = Arc::new(Mutex::new(Inbox::new(EventStore::open_in_memory()?)?));
    let gateway = InboxGateway::shared(Arc::clone(&shared));
    let path = |store: &EventStore| store.connection().path().unwrap_or_default().to_owned();
    assert_eq!(gateway.read_store(path).await?, "");

    let scratch = tempfile::tempdir()?;
    let replacement = EventStore::open(&scratch.path().join("b.db"), "inbox-gateway-test")?;
    let expected = path(&replacement);
    *shared.lock().map_err(|e| e.to_string())? = Inbox::new(replacement)?;
    let (read, read_only) = gateway
        .read_store(move |store| {
            let readonly = store
                .connection()
                .is_readonly(rusqlite::MAIN_DB)
                .unwrap_or(false);
            (path(store), readonly)
        })
        .await?;
    assert_eq!(read, expected, "the read stayed on the replaced store");
    assert!(read_only, "a file read ran on a writable connection");
    Ok(())
}

#[test]
fn a_shared_memory_projection_cannot_write_or_leave_a_transaction() -> TestResult {
    let mut store = EventStore::open_in_memory()?;
    let tx = store.governed_transaction()?;
    tx.execute_batch("CREATE TABLE snapshot_probe (value INTEGER)")?;
    tx.commit()?.discard();
    let inbox = Inbox::new(store)?;
    let insert = "INSERT INTO snapshot_probe VALUES (1)";
    // Prepare on the writer first, then try to reuse the exact same cache key.
    drop(inbox.store().connection().prepare_cached(insert)?);
    let shared = Arc::new(Mutex::new(inbox));
    let snapshot = InboxGateway::shared(shared.clone()).snapshot_source()?;
    let count = "SELECT count(*) FROM snapshot_probe";
    let (rows, write, begin) = snapshot.project(move |inbox| {
        let connection = inbox.store().connection();
        let rows = grapt_store::gateway::project_read_only(inbox.store(), || {
            connection.query_row(count, [], |row| row.get::<_, i64>(0))
        })
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
        Ok::<_, String>((
            rows,
            connection
                .prepare_cached(insert)
                .and_then(|mut stmt| stmt.execute([])),
            connection.execute_batch("BEGIN"),
        ))
    })??;
    assert_eq!(rows, 0);
    assert!(write.is_err(), "{write:?}");
    assert!(begin.is_err(), "{begin:?}");

    let mut inbox = shared.lock().map_err(|error| error.to_string())?;
    let connection = inbox.store().connection();
    assert!(connection.is_autocommit());
    assert_eq!(
        connection.query_row(count, [], |row| row.get::<_, i64>(0))?,
        0
    );
    let tx = inbox.store_mut().governed_transaction()?;
    assert_eq!(tx.execute(insert, [])?, 1);
    tx.commit()?.discard();
    Ok(())
}

#[test]
fn a_memory_store_projection_runs_on_the_writer_and_cannot_write() -> TestResult {
    let mut store = EventStore::open_in_memory()?;
    let tx = store.governed_transaction()?;
    tx.execute_batch("CREATE TABLE snapshot_probe (value INTEGER)")?;
    tx.execute("INSERT INTO snapshot_probe VALUES (7)", [])?;
    tx.commit()?.discard();
    let owner = InboxGatewayOwner::start(store, GatewayConfig::default())?;
    let gateway = owner.handle();
    let (rows, write, begin) = gateway.snapshot_source()?.project(|inbox| {
        let connection = inbox.store().connection();
        Ok::<_, String>((
            connection
                .query_row("SELECT sum(value) FROM snapshot_probe", [], |row| {
                    row.get::<_, i64>(0)
                })
                .map_err(|error| error.to_string())?,
            connection.execute("INSERT INTO snapshot_probe VALUES (1)", []),
            connection.execute_batch("BEGIN"),
        ))
    })??;
    assert_eq!(rows, 7, "the projection did not read the committed row");
    assert!(write.is_err(), "a memory snapshot wrote: {write:?}");
    assert!(
        begin.is_err(),
        "a memory snapshot began a transaction: {begin:?}"
    );
    let after = gateway.exclusive_blocking(|inbox| {
        let connection = inbox.store().connection();
        (
            connection.is_autocommit(),
            connection.query_row("SELECT count(*) FROM snapshot_probe", [], |row| {
                row.get::<_, i64>(0)
            }),
        )
    })?;
    assert!(after.0, "the projection left the writer in a transaction");
    assert_eq!(after.1?, 1, "the refused write left a row");
    Ok(())
}
