//! An execution start and its writer election commit together or not at all,
//! and an unconfirmed answer is read back rather than guessed.
use super::*;
use grapt_types::PromptCacheTtl;
use std::sync::atomic::{AtomicBool, Ordering};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// A store file whose Session is created, and its writer held, by another
/// store instance: the rightful writer a challenger may not fence by failing.
struct Contested {
    _dir: tempfile::TempDir,
    path: PathBuf,
    session: SessionId,
    execution: ExecutionId,
    authorities: (Arc<SystemClock>, Arc<OsRandomIds>),
    rightful: Inbox,
}

impl Contested {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("store.sqlite");
        let clock = Arc::new(SystemClock);
        let ids = Arc::new(OsRandomIds::seed().map_err(|error| error.to_string())?);
        let mut rightful = Inbox::new(grapt_store::EventStore::open(&path, "rightful")?)?;
        let seed = grapt_session::SessionSeed::new(
            grapt_types::ProjectId::new("prj_start_epoch").ok_or("project")?,
            dir.path()
                .to_str()
                .ok_or("fixture directory is not UTF-8")?,
            "start epoch fixture",
        )?;
        let authorities = DeterministicAuthorities::new(&*clock, &*ids);
        let session = SessionPorts::new(&mut rightful, &authorities)
            .create(&seed)?
            .session;
        Ok(Self {
            _dir: dir,
            path,
            session,
            execution: ExecutionId::new("exe_start_epoch").ok_or("execution id refused")?,
            authorities: (clock, ids),
            rightful,
        })
    }

    fn writer_epoch(&self) -> Result<i64, Box<dyn std::error::Error>> {
        Ok(rusqlite::Connection::open(&self.path)?.query_row(
            "SELECT epoch FROM aggregate_writer WHERE aggregate_family = 'session' AND aggregate_id = ?1",
            [self.session.as_str()],
            |row| row.get(0),
        )?)
    }

    fn challenger(
        &self,
    ) -> Result<crate::application::test_gateway::TestGateway, Box<dyn std::error::Error>> {
        Ok(crate::application::test_gateway::TestGateway::start(
            grapt_store::EventStore::open(&self.path, "challenger")?,
        )?)
    }

    fn starts(&self) -> Result<usize, Box<dyn std::error::Error>> {
        Ok(grapt_session::execution::read(
            self.rightful.store().connection(),
            &self.session,
            &self.execution,
        )?
        .len())
    }

    async fn start(
        &self,
        gateway: &InboxGateway,
    ) -> Result<
        (
            grapt_runtime::SessionWriter,
            Option<grapt_session::execution::Observation>,
        ),
        grapt_runtime::SessionWriterError,
    > {
        self.start_pinning(gateway, &self.execution, None).await
    }

    async fn start_pinning(
        &self,
        gateway: &InboxGateway,
        execution: &ExecutionId,
        pin: Option<PromptCacheTtl>,
    ) -> Result<
        (
            grapt_runtime::SessionWriter,
            Option<grapt_session::execution::Observation>,
        ),
        grapt_runtime::SessionWriterError,
    > {
        observations::elect_and_begin(
            gateway.clone(),
            self.authorities.clone(),
            self.session.clone(),
            execution.clone(),
            (true, pin),
        )
        .await
    }

    fn pinned(&self) -> Result<Option<PromptCacheTtl>, Box<dyn std::error::Error>> {
        let store = grapt_session::SessionStore::over(self.rightful.store());
        Ok(store.record(&self.session)?.prompt_cache_ttl)
    }

    async fn held_by(
        &self,
        gateway: &InboxGateway,
    ) -> Result<Option<grapt_store::FencedWriter>, Box<dyn std::error::Error>> {
        let aggregate = grapt_store::event::AggregateId::Session(self.session.clone());
        Ok(gateway
            .exclusive(move |inbox| inbox.store().fencing_token(&aggregate).ok())
            .await?)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_refused_in_sqlite_leaves_the_writer_epoch_unmoved() -> TestResult {
    let contested = Contested::new()?;
    let held = contested.writer_epoch()?;
    let challenger = contested.challenger()?;
    let gateway = challenger.gateway();

    // An engine error on the start's first append, after the election ran.
    rusqlite::Connection::open(&contested.path)?.execute_batch(
        "CREATE TRIGGER fail_start BEFORE INSERT ON event BEGIN SELECT * FROM absent_table; END;",
    )?;
    assert!(
        contested.start(&gateway).await.is_err(),
        "a faulted start was accepted"
    );
    assert_eq!(
        contested.writer_epoch()?,
        held,
        "a faulted start moved the writer epoch"
    );
    assert!(
        contested.held_by(&gateway).await?.is_none(),
        "a faulted start left a held epoch"
    );
    assert_eq!(
        contested.starts()?,
        0,
        "a faulted start left a lifecycle row"
    );

    rusqlite::Connection::open(&contested.path)?.execute_batch("DROP TRIGGER fail_start;")?;
    let (_, started) = contested.start(&gateway).await?;
    assert!(started.is_some(), "the retried start was not committed");
    assert!(contested.writer_epoch()? > held);
    Ok(())
}

/// Two service instances each prepare an unpinned Session's first turn, for
/// different lifetimes. Whichever pins first decides; the other is refused with
/// nothing committed, so it never sends the provider the lifetime it chose.
#[tokio::test(flavor = "multi_thread")]
async fn a_first_turn_that_loses_the_pin_to_another_lifetime_never_starts() -> TestResult {
    let contested = Contested::new()?;
    let winner = contested.challenger()?;
    let first = &contested.execution;
    contested
        .start_pinning(&winner.gateway(), first, Some(PromptCacheTtl::OneHour))
        .await?;
    let held = contested.writer_epoch()?;

    let loser = contested.challenger()?;
    let gateway = loser.gateway();
    let late = ExecutionId::new("exe_late_pin").ok_or("execution id refused")?;
    let refused = contested
        .start_pinning(&gateway, &late, Some(PromptCacheTtl::FiveMinutes))
        .await
        .err()
        .ok_or("a turn prepared for another lifetime started")?;
    assert!(refused.nothing_committed(), "{refused}");
    assert!(refused.to_string().contains("cached for 1h"), "{refused}");
    assert_eq!(contested.writer_epoch()?, held, "it took the writer");
    assert!(contested.held_by(&gateway).await?.is_none());
    let connection = contested.rightful.store().connection();
    let starts = grapt_session::execution::read(connection, &contested.session, &late)?;
    assert!(starts.is_empty(), "the refused turn left a lifecycle row");
    assert_eq!(contested.pinned()?, Some(PromptCacheTtl::OneHour));

    // The same turn prepared again, for the pinned lifetime, starts.
    contested
        .start_pinning(&gateway, &late, Some(PromptCacheTtl::OneHour))
        .await?;
    assert_eq!(contested.pinned()?, Some(PromptCacheTtl::OneHour));
    Ok(())
}

/// Runs the first commit, then panics: the election and its start are
/// durable, and the gateway's answer cannot say so.
#[derive(Debug)]
struct PanicAfterCommit(AtomicBool);

impl grapt_store::commit_executor::CommitExecutor for PanicAfterCommit {
    fn execute(&self, work: &mut dyn FnMut()) {
        work();
        if self.0.swap(false, Ordering::SeqCst) {
            panic!("injected panic after COMMIT");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_whose_commit_answer_is_lost_is_read_back_and_held() -> TestResult {
    let contested = Contested::new()?;
    let held = contested.writer_epoch()?;
    let challenger = contested.challenger()?;
    challenger.on_writer(|inbox| {
        inbox
            .store_mut()
            .install_commit_executor(Arc::new(PanicAfterCommit(AtomicBool::new(true))))
    })?;
    let gateway = challenger.gateway();

    let (writer, started) = contested.start(&gateway).await?;
    assert!(started.is_some(), "the committed start was not read back");
    assert_eq!(contested.writer_epoch()?, held + 1);
    assert_eq!(
        contested.held_by(&gateway).await?,
        Some(writer.writer()),
        "the committed election was not held"
    );
    assert_eq!(
        contested.starts()?,
        1,
        "the read-back recorded a second start"
    );
    Ok(())
}

fn lost_reply(session: &SessionId) -> grapt_runtime::SessionWriterError {
    grapt_runtime::SessionWriterError::Unreachable {
        session: session.as_str().to_owned(),
        source: grapt_store::gateway::GatewayError::OutcomeUnknown,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_back_that_fails_keeps_the_start_uncertain() -> TestResult {
    let contested = Contested::new()?;
    let owner = grapt_session::inbox::InboxGatewayOwner::start(
        grapt_store::EventStore::open(&contested.path, "challenger")?,
        grapt_store::gateway::GatewayConfig::default(),
    )?;
    let closed = owner.handle();
    drop(owner.close().await?);
    let answer = observations::reconcile(
        closed,
        contested.session.clone(),
        contested.execution.clone(),
        true,
        lost_reply(&contested.session),
    )
    .await;
    match answer {
        Err(error) => assert!(
            !error.nothing_committed(),
            "a failed read-back turned an uncertain start into nothing committed: {error}"
        ),
        Ok(_) => return Err("a closed store attached a writer".into()),
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_execution_with_a_durable_terminal_is_never_reopened() -> TestResult {
    let contested = Contested::new()?;
    let challenger = contested.challenger()?;
    let gateway = challenger.gateway();
    contested.start(&gateway).await?;
    let (clock, ids) = contested.authorities.clone();
    let (session, execution) = (contested.session.clone(), contested.execution.clone());
    gateway
        .exclusive(move |inbox| {
            grapt_session::service_state::lifecycle::settle(
                inbox.store_mut(),
                &DeterministicAuthorities::new(&*clock, &*ids),
                &session,
                &execution,
                grapt_session::execution::Outcome::Interrupted,
            )
        })
        .await??;
    let answer = observations::reconcile(
        gateway,
        contested.session.clone(),
        contested.execution.clone(),
        true,
        lost_reply(&contested.session),
    )
    .await;
    match answer {
        Err(error) => assert!(!error.nothing_committed()),
        Ok(_) => return Err("a settled execution was reopened".into()),
    }
    Ok(())
}
