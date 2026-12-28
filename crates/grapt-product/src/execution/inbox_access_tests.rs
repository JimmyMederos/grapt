//! Execution's reads never wait on the reader pool, and the continuity pair
//! is read while the writer is held.
use super::*;
use crate::application::test_gateway::TestGateway;
use crate::application::test_readers::HeldReaders;
use std::time::Duration;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn session_on(
    fixture: &TestGateway,
    directory: &Path,
    authorities: &(Arc<SystemClock>, Arc<OsRandomIds>),
) -> Result<SessionId, Box<dyn std::error::Error>> {
    let seed = grapt_session::SessionSeed::new(
        grapt_types::ProjectId::new("prj_inbox_access").ok_or("project")?,
        directory.to_str().ok_or("fixture directory is not UTF-8")?,
        "inbox access fixture",
    )?;
    let (clock, ids) = (Arc::clone(&authorities.0), Arc::clone(&authorities.1));
    Ok(fixture.on_writer(move |inbox| {
        let authorities = DeterministicAuthorities::new(&*clock, &*ids);
        SessionPorts::new(inbox, &authorities)
            .create(&seed)
            .map(|created| created.session)
    })??)
}

/// Poll `future` once, so work it submits is admitted to the writer queue
/// before anything submitted after this returns.
async fn admit<F: std::future::Future + Unpin>(future: &mut F) -> TestResult {
    let polled = std::future::poll_fn(|context| {
        std::task::Poll::Ready(std::pin::Pin::new(&mut *future).poll(context).is_pending())
    })
    .await;
    if polled {
        Ok(())
    } else {
        Err("the future finished before the writer ran it".into())
    }
}

fn authorities() -> Result<(Arc<SystemClock>, Arc<OsRandomIds>), String> {
    Ok((
        Arc::new(SystemClock),
        Arc::new(OsRandomIds::seed().map_err(|error| error.to_string())?),
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reads_answer_and_timers_fire_while_every_reader_is_held() -> TestResult {
    let dir = tempfile::tempdir()?;
    let authorities = authorities()?;
    let fixture = TestGateway::start(grapt_store::EventStore::open(
        &dir.path().join("store.sqlite"),
        "saturated",
    )?)?;
    fixture.on_writer(|inbox| {
        grapt_session::instruction::InstructionService::ensure_tables(inbox.store_mut())
    })??;
    let session = session_on(&fixture, dir.path(), &authorities)?;
    let pool = fixture
        .on_writer(|inbox| inbox.store().read_pool())??
        .ok_or("reader pool")?;
    let held = HeldReaders::new(pool)?;
    let (clock, ids) = authorities;
    let access = InboxAccess::new(fixture.gateway(), clock, ids);
    let timer = tokio::spawn(async {
        let started = tokio::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(100)).await;
        started.elapsed()
    });

    access.record(&session).await?;
    let owner = session.clone();
    // The publication refresh's config revision and settlement's usage read.
    access.read_blocking(move |inbox| {
        crate::application::session_config::revision(inbox, &owner).map_err(std::io::Error::other)
    })?;
    let (owner, attempt) = (
        session.clone(),
        PhysicalAttemptId::new("pat_saturated").ok_or("attempt")?,
    );
    access.read_blocking(move |inbox| {
        crate::continuation::admission::confirmed_usage_in(inbox, &owner, &attempt, |_| {})
            .map(drop)
    })?;
    let elapsed = timer.await?;
    assert!(
        elapsed < Duration::from_secs(1),
        "a held reader pool stalled the runtime for {elapsed:?}"
    );
    drop(held);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_continuity_pair_is_read_while_the_writer_is_held() -> TestResult {
    let dir = tempfile::tempdir()?;
    let authorities = authorities()?;
    let fixture = TestGateway::start(grapt_store::EventStore::open_in_memory()?)?;
    fixture.on_writer(|inbox| {
        grapt_session::instruction::InstructionService::ensure_tables(inbox.store_mut())
    })??;
    let session = session_on(&fixture, dir.path(), &authorities)?;
    let probe = fixture.gateway();
    let (clock, ids) = authorities;
    let access = InboxAccess::new(fixture.gateway(), clock, ids);
    let custody = Arc::new(Mutex::new(
        crate::application::session_capabilities::SessionCapabilities::default(),
    ));

    // Hold the writer so the pair's read and a later binding queue in order.
    let (started, wait_started) = std::sync::mpsc::sync_channel(0);
    let (open, wait_open) = std::sync::mpsc::sync_channel::<()>(0);
    let gate = {
        let probe = probe.clone();
        tokio::spawn(async move {
            probe
                .exclusive(move |_| {
                    let _ = started.send(());
                    let _ = wait_open.recv();
                })
                .await
        })
    };
    tokio::task::block_in_place(|| wait_started.recv())?;
    let mut pairing = Box::pin(publication::continuity_pairing(
        &access,
        Arc::clone(&custody),
        &session,
        crate::application::session_config::Revision::Folder,
    ));
    admit(&mut pairing).await?;
    // The writer runs this after the pair's job. A pair that read custody
    // outside that job would see the binding it installs.
    let (bound, target) = (Arc::clone(&custody), session.clone());
    let mut binding = Box::pin(probe.exclusive(move |_| {
        bound
            .lock()
            .map(|mut custody| {
                custody
                    .producer_bindings
                    .insert(target, Arc::new(std::sync::atomic::AtomicBool::new(true)));
            })
            .map_err(|_| "custody poisoned".to_owned())
    }));
    admit(&mut binding).await?;
    open.send(())?;
    gate.await??;
    binding.await??;
    let pair = pairing.await;
    assert!(
        matches!(pair, Some((false, None))),
        "the continuity token was not read in the pair's writer job: {pair:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cached_writer_token_is_not_ownership_after_a_takeover() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("store.sqlite");
    let authorities = authorities()?;
    let first = TestGateway::start(grapt_store::EventStore::open(&path, "first")?)?;
    let session = session_on(&first, dir.path(), &authorities)?;
    let (clock, ids) = authorities;
    let access = InboxAccess::new(first.gateway(), clock, ids);
    assert!(
        access.holds_writer(&session).await?,
        "the creator is not the writer"
    );

    // Another instance takes the Session over: epoch 1 stays cached here.
    let mut second = grapt_store::EventStore::open(&path, "second")?;
    second.elect_writer(&grapt_store::event::AggregateId::Session(session.clone()))?;
    assert!(
        !access.holds_writer(&session).await?,
        "a fenced cached token was taken as ownership"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_ownership_query_answers_an_error() -> TestResult {
    let dir = tempfile::tempdir()?;
    let session: SessionId = "ses_unreadable_owner"
        .parse()
        .map_err(|_| "session id refused")?;
    let owner = grapt_session::inbox::InboxGatewayOwner::start(
        grapt_store::EventStore::open(&dir.path().join("store.sqlite"), "closed")?,
        grapt_store::gateway::GatewayConfig::default(),
    )?;
    let closed = owner.handle();
    drop(owner.close().await?);
    let (clock, ids) = authorities()?;
    let access = InboxAccess::new(closed, clock, ids);
    let owned = access.holds_writer(&session).await;
    assert!(owned.is_err());
    assert!(
        run::failed_start_refusal(owned).is_some(),
        "an unconfirmed writer recorded a failed start"
    );
    Ok(())
}
