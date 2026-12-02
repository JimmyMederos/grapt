//! Execution's reads never wait on the reader pool, and the continuity pair
//! is read while the writer is held.
use super::*;
use crate::dogfood::test_readers::HeldReaders;
use std::time::Duration;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn session_on(
    inbox: &mut Inbox,
    directory: &Path,
    authorities: &(Arc<SystemClock>, Arc<OsRandomIds>),
) -> Result<SessionId, Box<dyn std::error::Error>> {
    let seed = grapt_session::SessionSeed::new(
        grapt_types::ProjectId::new("prj_inbox_access").ok_or("project")?,
        directory.to_str().ok_or("fixture directory is not UTF-8")?,
        "inbox access fixture",
    )?;
    let (clock, ids) = authorities;
    let authorities = DeterministicAuthorities::new(&**clock, &**ids);
    Ok(SessionPorts::new(inbox, &authorities)
        .create(&seed)?
        .session)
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
    let mut inbox = Inbox::new(grapt_store::EventStore::open(
        &dir.path().join("store.sqlite"),
        "saturated",
    )?)?;
    let session = session_on(&mut inbox, dir.path(), &authorities)?;
    let held = HeldReaders::new(inbox.store().read_pool()?.ok_or("reader pool")?)?;
    let (clock, ids) = authorities;
    let access = InboxAccess::new(
        InboxGateway::shared(Arc::new(Mutex::new(inbox))),
        clock,
        ids,
    );
    let timer = tokio::spawn(async {
        let started = tokio::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(100)).await;
        started.elapsed()
    });

    access.record(&session).await?;
    let owner = session.clone();
    // The publication refresh's config revision and settlement's usage read.
    access.read_blocking(move |inbox| crate::dogfood::session_config::revision(inbox, &owner))?;
    let (owner, attempt) = (
        session.clone(),
        PhysicalAttemptId::new("pat_saturated").ok_or("attempt")?,
    );
    access.read_blocking(move |inbox| {
        crate::dogfood::continuation::admission::confirmed_usage_in(inbox, &owner, &attempt)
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
    let mut inbox = Inbox::new(grapt_store::EventStore::open_in_memory()?)?;
    grapt_instruction::InstructionService::ensure_tables(inbox.store_mut())?;
    let session = session_on(&mut inbox, dir.path(), &authorities)?;
    let shared = Arc::new(Mutex::new(inbox));
    let (clock, ids) = authorities;
    let access = InboxAccess::new(InboxGateway::shared(Arc::clone(&shared)), clock, ids);
    let custody = Arc::new(Mutex::new(
        crate::dogfood::session_capabilities::SessionCapabilities::default(),
    ));

    // Provisioning takes the writer, then custody. Hold custody here so the
    // pair's read stops between its identity read and its token read.
    let (locked, wait_locked) = std::sync::mpsc::sync_channel(0);
    let (release, wait_release) = std::sync::mpsc::sync_channel::<()>(0);
    let holder = {
        let custody = Arc::clone(&custody);
        std::thread::spawn(move || {
            let _held = custody.lock();
            let _ = locked.send(());
            let _ = wait_release.recv();
        })
    };
    wait_locked.recv()?;
    let pairing = {
        let session = session.clone();
        tokio::spawn(async move {
            publication::continuity_pairing(&access, custody, &session, None).await
        })
    };
    let mut writer_held = false;
    for _ in 0..200 {
        if shared.try_lock().is_err() {
            writer_held = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    release.send(())?;
    holder.join().map_err(|_| "custody holder panicked")?;
    let pair = pairing.await?;
    assert!(
        matches!(pair, Some((false, None))),
        "the continuity pair was not read: {pair:?}"
    );
    assert!(
        writer_held,
        "the continuity token was read after the writer was released"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cached_writer_token_is_not_ownership_after_a_takeover() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("store.sqlite");
    let authorities = authorities()?;
    let mut first = Inbox::new(grapt_store::EventStore::open(&path, "first")?)?;
    let session = session_on(&mut first, dir.path(), &authorities)?;
    let (clock, ids) = authorities;
    let access = InboxAccess::new(
        InboxGateway::shared(Arc::new(Mutex::new(first))),
        clock,
        ids,
    );
    assert!(
        access.holds_writer(&session).await?,
        "the creator is not the writer"
    );

    // Another instance takes the Session over: epoch 1 stays cached here.
    let mut second = grapt_store::EventStore::open(&path, "second")?;
    second.elect_writer(&grapt_event::AggregateId::Session(session.clone()))?;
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
    let owner = grapt_inbox::InboxGatewayOwner::start(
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
