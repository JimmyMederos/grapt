//! A held or full writer is a retryable wait, a read the caller gave up on
//! never runs, and history reads never wait for the writer.
use crate::application::ServerApplication;
use crate::read_refusal::ReadRefusal;
use grapt_session::inbox::InboxGateway;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Fixture {
    app: Arc<ServerApplication>,
    session: grapt_types::SessionId,
    root: tempfile::TempDir,
    _driver: crate::prompt_driver::PromptDriver,
}

/// An application over a file store with independent readers, or over a
/// memory store whose reads run on the writer.
fn fixture(file: bool) -> Result<Fixture, Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let store = if file {
        grapt_store::EventStore::open(&root.path().join("writer.sqlite3"), "writer")?
    } else {
        grapt_store::EventStore::open_in_memory()?
    };
    let (app, driver) = crate::application::test_provider::open(
        root.path(),
        store,
        &crate::production::tests::projection_target()?,
        crate::application::event_hub()?,
        crate::plugin_runtime::PluginRuntime::empty(),
    )?;
    let session = app.create_session_record(&seed(&app, &root)?)?;
    Ok(Fixture {
        app,
        session,
        root,
        _driver: driver,
    })
}

fn seed(
    app: &ServerApplication,
    root: &tempfile::TempDir,
) -> Result<grapt_session::SessionSeed, Box<dyn std::error::Error>> {
    Ok(grapt_session::SessionSeed::new(
        app.catalog_snapshot().project.clone(),
        root.path().to_str().ok_or("workspace path")?.to_owned(),
        "writer refusal fixture",
    )?)
}

/// Occupies the writer until dropped.
struct HeldWriter {
    open: std::sync::mpsc::SyncSender<()>,
    job: tokio::task::JoinHandle<Result<(), grapt_store::gateway::GatewayError>>,
}

impl HeldWriter {
    fn hold(gateway: &InboxGateway) -> Result<Self, Box<dyn std::error::Error>> {
        let (started, wait_started) = std::sync::mpsc::sync_channel(0);
        let (open, wait_open) = std::sync::mpsc::sync_channel::<()>(0);
        let gateway = gateway.clone();
        let job = tokio::spawn(async move {
            gateway
                .exclusive(move |_| {
                    let _ = started.send(());
                    let _ = wait_open.recv();
                })
                .await
        });
        tokio::task::block_in_place(|| wait_started.recv())?;
        Ok(Self { open, job })
    }

    async fn release(self) -> TestResult {
        self.open.send(())?;
        Ok(self.job.await??)
    }
}

/// Admit no-op jobs behind a held writer until its queue refuses one.
async fn fill_queue(
    gateway: &InboxGateway,
) -> Result<Vec<impl Sized + '_>, Box<dyn std::error::Error>> {
    let mut queued = Vec::new();
    loop {
        let mut job = Box::pin(gateway.exclusive(|_| ()));
        let polled = std::future::poll_fn(|context| {
            std::task::Poll::Ready(std::future::Future::poll(job.as_mut(), context))
        })
        .await;
        match polled {
            std::task::Poll::Pending => queued.push(job),
            std::task::Poll::Ready(Err(grapt_store::gateway::GatewayError::StorageStalled)) => {
                return Ok(queued)
            }
            std::task::Poll::Ready(other) => {
                return Err(format!("a queued no-op answered early: {other:?}").into())
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_writer_queue_is_a_retryable_wait() -> TestResult {
    let fixture = fixture(true)?;
    let gateway = fixture.app.inbox_gateway();
    let held = HeldWriter::hold(&gateway)?;
    let queued = fill_queue(&gateway).await?;

    let lookup = crate::application::context::require_session(&fixture.app, &fixture.session);
    let writer = fixture.app.ensure_session_writer(&fixture.session);
    let created = fixture
        .app
        .create_session(&seed(&fixture.app, &fixture.root)?, None);

    drop(queued);
    held.release().await?;
    assert!(
        matches!(
            lookup,
            Err(grapt_api::wire::SessionLookupApplicationError::Unavailable)
        ),
        "a full queue was not a retryable lookup: {lookup:?}"
    );
    assert!(
        writer.as_ref().is_err_and(super::WriterRefusal::is_busy),
        "a full queue was not a busy writer preflight: {writer:?}"
    );
    assert!(
        created.as_ref().is_err_and(super::WriterRefusal::is_busy),
        "a full queue was not a busy create: {created:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_overdue_memory_read_never_runs_before_its_caller_times_out() -> TestResult {
    let fixture = fixture(false)?;
    let gateway = fixture.app.inbox_gateway();
    let held = HeldWriter::hold(&gateway)?;
    let ran = Arc::new(AtomicBool::new(false));
    let witness = Arc::clone(&ran);
    let mut read = fixture.app.read_projection(
        move |_| {
            witness.store(true, Ordering::SeqCst);
            Ok::<_, String>(())
        },
        |detail| detail,
    );
    // Poll once so the read is queued, then let its deadline pass without
    // polling it again: the caller's timeout never gets the chance to cancel.
    let pending = std::future::poll_fn(|context| {
        std::task::Poll::Ready(read.as_mut().poll(context).is_pending())
    })
    .await;
    // The held job is running, not queued: the first queued job is the read.
    let enqueue_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while gateway.queued() == 0 {
        assert!(
            tokio::time::Instant::now() < enqueue_deadline,
            "the overdue memory read never reached the held writer queue"
        );
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(
        crate::application::read_projection::READ_WAIT_DEADLINE
            + std::time::Duration::from_millis(300),
    )
    .await;
    held.release().await?;
    // The overdue read was queued first, so it has been popped by now.
    gateway.exclusive(|_| ()).await?;
    let answered = read.await;

    assert!(pending, "the read answered before it reached the writer");
    assert!(!ran.load(Ordering::SeqCst), "a read ran after its deadline");
    assert_eq!(answered, Err(ReadRefusal::Busy.detail().to_owned()));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_memory_read_the_caller_gave_up_on_never_runs() -> TestResult {
    let fixture = fixture(false)?;
    let gateway = fixture.app.inbox_gateway();
    let held = HeldWriter::hold(&gateway)?;
    let ran = Arc::new(AtomicBool::new(false));
    let witness = Arc::clone(&ran);
    let read = fixture
        .app
        .read_projection(
            move |_| {
                witness.store(true, Ordering::SeqCst);
                Ok::<_, String>(())
            },
            |detail| detail,
        )
        .await;
    // A full queue refuses with the same retryable detail.
    let queued = fill_queue(&gateway).await?;
    let full = fixture
        .app
        .read_projection(|_| Ok::<_, String>(()), |detail| detail)
        .await;
    drop(queued);
    held.release().await?;
    // The given-up read was queued first, so it has been popped by now.
    gateway.exclusive(|_| ()).await?;

    assert_eq!(read, Err(ReadRefusal::Busy.detail().to_owned()));
    assert_eq!(full, Err(ReadRefusal::Busy.detail().to_owned()));
    assert!(
        !ran.load(Ordering::SeqCst),
        "a read ran after its caller gave up"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_reads_answer_while_the_writer_is_held() -> TestResult {
    let fixture = fixture(true)?;
    let held = HeldWriter::hold(&fixture.app.inbox_gateway())?;
    let (app, session) = (fixture.app.clone(), fixture.session.clone());
    let page = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        tokio::task::spawn_blocking(move || {
            crate::tools::read_history::read(
                &app,
                &session,
                crate::tools::read_history::Request::List {
                    cursor: None,
                    max_bytes: None,
                },
            )
        }),
    )
    .await;
    held.release().await?;
    let page = page.map_err(|_| "the history read waited for the writer")???;
    assert!(!page.is_empty(), "the history read answered nothing");
    Ok(())
}

#[test]
fn a_missing_writer_record_keeps_its_session_store_cause() -> TestResult {
    use std::error::Error;
    let fixture = fixture(false)?;
    let missing = "ses_missing".parse()?;
    let error = fixture
        .app
        .get_record(&missing)
        .err()
        .ok_or("session unexpectedly exists")?;
    let port = error
        .source()
        .and_then(|cause| cause.downcast_ref::<grapt_runtime::SessionPortError>())
        .ok_or("record refusal lost its port error")?;
    assert_eq!(error.to_string(), port.to_string());
    assert!(matches!(
        port.source()
            .and_then(|cause| cause.downcast_ref::<grapt_session::SessionStoreError>()),
        Some(grapt_session::SessionStoreError::Unknown { .. })
    ));
    Ok(())
}
