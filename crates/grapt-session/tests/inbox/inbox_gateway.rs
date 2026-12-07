//! The inbox through the store gateway: concurrent admissions and pooled
//! reads, refused writes, resume authority durability, and close.
use grapt_session::inbox::{AdmitRequest, Inbox, InboxGateway, InboxGatewayOwner, InboxProjector};
use grapt_store::gateway::{GatewayConfig, GatewayError, WriteFailure};
use grapt_store::{AggregateId, AppendInput, EventStore};
use grapt_types::{DeliveryMode, EventId, EventVersion, MessageId, SessionId};
use serde_json::json;
use std::path::Path;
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

#[test]
fn a_memory_store_projection_runs_on_the_writer_and_cannot_write() -> TestResult {
    let mut store = EventStore::open_in_memory()?;
    let tx = store.governed_transaction()?;
    tx.execute_batch("CREATE TABLE snapshot_probe (value INTEGER)")?;
    tx.execute("INSERT INTO snapshot_probe VALUES (7)", [])?;
    tx.commit()?.discard();
    let owner = InboxGatewayOwner::start(store, GatewayConfig::default())?;
    let gateway = owner.handle();
    let insert = "INSERT INTO snapshot_probe VALUES (1)";
    // Prepared on the writer first, so the projection reuses the same cache key.
    gateway.exclusive_blocking(move |inbox| {
        inbox.store().connection().prepare_cached(insert).map(drop)
    })??;
    let (rows, write, cached, begin) = gateway.snapshot_source()?.project(move |inbox| {
        let connection = inbox.store().connection();
        // A nested read-only projection ends its own guard, never the outer one.
        let rows = grapt_store::gateway::project_read_only(inbox.store(), || {
            connection.query_row("SELECT sum(value) FROM snapshot_probe", [], |row| {
                row.get::<_, i64>(0)
            })
        })
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
        Ok::<_, String>((
            rows,
            connection.execute(insert, []),
            connection
                .prepare_cached(insert)
                .and_then(|mut statement| statement.execute([])),
            connection.execute_batch("BEGIN"),
        ))
    })??;
    assert_eq!(rows, 7, "the projection did not read the committed row");
    assert!(write.is_err(), "a memory snapshot wrote: {write:?}");
    assert!(cached.is_err(), "a cached statement wrote: {cached:?}");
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
