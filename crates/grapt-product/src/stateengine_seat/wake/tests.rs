//! Waking bound Sessions through the real application, its writer and its
//! driver. A bound Session needs StateEngine continuity before it asks a
//! provider, which this fixture has none of, so a wake is observed where it
//! lands: the input an execution takes, or the one left pending.
use super::*;
use crate::wire_dto::decode;
use grapt_api::wire::InstructionEntryKeyDto;
use std::time::Duration;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const PROJECT: &str = "prj_fixture";
const AGENT: &str = "ag_fixture";

/// Whether and when admitted wakes are executed.
enum Drive {
    Now,
    /// Never: they stay pending in a driver held open.
    Never,
    /// Once the service, waiting for its provider, connects.
    OnceConnected,
}

struct Fixture {
    root: tempfile::TempDir,
    app: Arc<ServerApplication>,
    principal: SealedPrincipal,
    wake: MailWake,
    bound: SessionId,
    unbound: SessionId,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    /// A driver held open but never run, so scheduled wakes wait in it.
    idle: Option<crate::prompt_driver::PromptDriver>,
}

impl Fixture {
    async fn start(drive: Drive) -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let store = grapt_store::EventStore::open(&root.path().join("seat.sqlite3"), "seat-mail")?;
        let (app, mut driver) = crate::application::test_provider::open(
            root.path(),
            store,
            &crate::production::tests::projection_target()?,
            crate::application::event_hub()?,
            crate::plugin_runtime::PluginRuntime::empty(),
        )?;
        let principal = crate::host_control::tests::register_host(root.path(), &app)?;
        let session = |title: &str| -> TestResult<SessionId> {
            Ok(app.create_session_record(&grapt_session::SessionSeed::new(
                app.catalog_snapshot().project.clone(),
                root.path().to_str().ok_or("workspace path")?.to_owned(),
                title,
            )?)?)
        };
        let (bound, unbound) = (session("bound seat")?, session("another seat")?);
        identify(&app, &bound, AGENT)?;
        identify(&app, &unbound, "ag_other")?;
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let mut idle = None;
        let mut wake_with = (Arc::clone(&app), principal.clone());
        match drive {
            Drive::Now => drop(tokio::spawn(async move {
                driver
                    .run_until(async {
                        let _ = stopped.await;
                    })
                    .await
            })),
            Drive::Never => idle = Some(driver),
            Drive::OnceConnected => {
                wake_with = connect(&app, driver, principal.clone(), stopped).await?;
            }
        }
        let wake = MailWake::new(
            wake_with.0,
            wake_with.1,
            tokio::runtime::Handle::current(),
            PROJECT.to_owned(),
        );
        Ok(Self {
            root,
            app,
            principal,
            wake,
            bound,
            unbound,
            stop: Some(stop),
            idle,
        })
    }

    /// A bound Session of the seat that the retention cleanup hid. One the user
    /// deleted is bound to nothing.
    async fn deleted_binding(&self) -> TestResult {
        let gone = self
            .app
            .create_session_record(&grapt_session::SessionSeed::new(
                self.app.catalog_snapshot().project.clone(),
                self.root
                    .path()
                    .to_str()
                    .ok_or("workspace path")?
                    .to_owned(),
                "deleted seat",
            )?)?;
        identify(&self.app, &gone, AGENT)?;
        let app = Arc::clone(&self.app);
        self.app
            .inbox_gateway()
            .exclusive(move |inbox| {
                let authorities =
                    grapt_types::DeterministicAuthorities::new(&*app.clock, &*app.ids);
                grapt_session::tombstone_session(inbox.store_mut(), &authorities, &gone)
            })
            .await??;
        Ok(())
    }

    /// The mail wakes pending on `session`, by the notice each names.
    async fn pending(&self, session: &SessionId) -> TestResult<Vec<String>> {
        let session = session.clone();
        let pending = self
            .app
            .inbox_gateway()
            .exclusive(move |inbox| inbox.pending_inputs(&session))
            .await??;
        Ok(pending
            .iter()
            .filter_map(|input| input.metadata.as_ref()?.get(MARK)?.as_str())
            .map(str::to_owned)
            .collect())
    }

    async fn seq(&self, input: MessageId) -> TestResult<u64> {
        let session = self.bound.clone();
        let seq = self
            .app
            .inbox_gateway()
            .exclusive(move |inbox| inbox.admission_coordinates_in(&session, &input))
            .await??
            .seq;
        Ok(seq)
    }

    /// Wait until no mail wake is pending on the bound Session.
    async fn taken(&self) -> TestResult {
        for _ in 0..500 {
            if self.pending(&self.bound).await?.is_empty() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Err("no execution took the wake".into())
    }
}

/// Bind `session` to `agent` in the seat's project, as `session provision` does.
fn identify(app: &ServerApplication, session: &SessionId, agent: &str) -> TestResult {
    crate::application::context::put(
        app,
        session.clone(),
        InstructionEntryKeyDto::parse("stateengine-identity".into()).ok_or("key")?,
        decode(json!({"value":{"scope":"project","project_id":PROJECT,"agent_id":agent}}))?,
    )
    .map_err(|error| format!("identity refused: {error:?}"))?;
    Ok(())
}

/// Run a service that waits for its provider, connect it, and return what
/// its seat was handed once it did.
async fn connect(
    app: &Arc<ServerApplication>,
    mut driver: crate::prompt_driver::PromptDriver,
    principal: SealedPrincipal,
    stopped: tokio::sync::oneshot::Receiver<()>,
) -> TestResult<super::super::WakeWith> {
    let (connected, connection) = tokio::sync::oneshot::channel();
    let mut service = crate::server_composition::ServiceDriver::pending(connection);
    service.attach_auto_resume_principal(principal);
    let mut target = service.seat_wake();
    if target.borrow().is_some() {
        return Err("a service with no provider offered a wake".into());
    }
    drop(tokio::spawn(async move {
        service
            .run_until_shutdown(async {
                let _ = stopped.await;
                crate::execution_types::StopReason::ServiceStopped
            })
            .await
    }));
    driver.attach_auto_resume_app(Arc::clone(app));
    connected.send(driver).map_err(|_| "the service stopped")?;
    let ready = tokio::time::timeout(Duration::from_secs(5), target.wait_for(Option::is_some));
    let wake_with = ready.await??.clone().ok_or("no wake")?;
    Ok(wake_with)
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

fn notice(id: &str) -> Notice {
    Notice {
        seq: 0,
        id: id.to_owned(),
    }
}

fn woken(count: usize) -> Woken {
    Woken {
        woken: count,
        ..Woken::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_bound_session_runs_its_wake_and_a_replayed_notice_admits_nothing() -> TestResult {
    let fixture = Fixture::start(Drive::Now).await?;
    assert_eq!(fixture.wake.wake(AGENT, &notice("ev_one")).await?, woken(1));
    fixture.taken().await?;
    assert!(fixture.pending(&fixture.unbound).await?.is_empty());
    let input = input_for(&fixture.bound, "ev_one")?;
    let admitted = fixture.seq(input.clone()).await?;
    // The same notice again, as after a reconnect: no second input.
    fixture.wake.wake(AGENT, &notice("ev_one")).await?;
    assert_eq!(fixture.seq(input).await?, admitted);
    assert!(fixture.pending(&fixture.bound).await?.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notices_during_one_turn_hold_one_prompt_slot_and_one_pending_wake() -> TestResult {
    let fixture = Fixture::start(Drive::Never).await?;
    assert_eq!(fixture.wake.wake(AGENT, &notice("ev_1")).await?, woken(1));
    let coalesced = Woken {
        coalesced: 1,
        ..Woken::default()
    };
    for later in ["ev_2", "ev_3", "ev_4", "ev_5"] {
        assert_eq!(fixture.wake.wake(AGENT, &notice(later)).await?, coalesced);
    }
    assert_eq!(fixture.pending(&fixture.bound).await?, ["ev_1"]);
    assert!(fixture.pending(&fixture.unbound).await?.is_empty());
    let mut free = Vec::new();
    while let Some(reservation) = fixture.app.reserve_prompt_slot() {
        free.push(reservation);
    }
    let all = grapt_engine::wake_custody::MAX_ACTIVE_EXECUTIONS;
    assert_eq!(free.len(), all - 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replayed_notice_for_a_taken_wake_takes_no_other_work() -> TestResult {
    let fixture = Fixture::start(Drive::Now).await?;
    assert_eq!(fixture.wake.wake(AGENT, &notice("ev_one")).await?, woken(1));
    fixture.taken().await?;
    // Its own task has ended, so no drain of its own can take what follows.
    freed(&fixture.wake, &fixture.bound).await?;
    let queued = queue_human(&fixture, "msg_unrelated_queued").await?;
    // A restarted service replays the notice to a fresh seat.
    let replay = MailWake::new(
        Arc::clone(&fixture.app),
        fixture.principal.clone(),
        tokio::runtime::Handle::current(),
        PROJECT.to_owned(),
    );
    assert_eq!(replay.wake(AGENT, &notice("ev_one")).await?, woken(1));
    tokio::time::sleep(Duration::from_millis(500)).await;
    let session = fixture.bound.clone();
    let pending = fixture
        .app
        .inbox_gateway()
        .exclusive(move |inbox| inbox.pending_inputs(&session))
        .await??;
    assert!(pending.iter().any(|input| input.input == queued));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_refusing_its_wake_keeps_no_other_from_waking() -> TestResult {
    let fixture = Fixture::start(Drive::Now).await?;
    fixture.deleted_binding().await?;
    let outcome = fixture.wake.wake(AGENT, &notice("ev_one")).await?;
    let expected = Woken {
        failed: 1,
        ..woken(1)
    };
    assert_eq!(outcome, expected);
    fixture.taken().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_a_stop_holds_is_not_restarted() -> TestResult {
    let fixture = Fixture::start(Drive::Now).await?;
    let (app, session) = (Arc::clone(&fixture.app), fixture.bound.clone());
    tokio::task::spawn_blocking(move || app.hold_after_stop_for_test(&session)).await??;
    let held = Woken {
        held: 1,
        ..Woken::default()
    };
    assert_eq!(fixture.wake.wake(AGENT, &notice("ev_one")).await?, held);
    let input = input_for(&fixture.bound, "ev_one")?;
    assert!(
        fixture.seq(input).await.is_err(),
        "a held Session was given a wake"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pending_wake_nothing_will_take_is_driven() -> TestResult {
    let fixture = Fixture::start(Drive::Now).await?;
    // Left by an earlier process: admitted, but no execution owns it.
    let leftover = Synthetic {
        session: fixture.bound.clone(),
        input: input_for(&fixture.bound, "ev_old")?,
        text: TEXT.to_owned(),
        description: Some(DESCRIPTION.to_owned()),
        metadata: Some(json!({ MARK: "ev_old" })),
        delivery: DeliveryMode::Steer,
        resume: false,
        admission: SyntheticAdmission::Ordinary,
    };
    let principal = fixture.principal.clone();
    let admitted = fixture.app.schedule_synthetic(principal, leftover).await;
    admitted.map_err(|error| error.to_string())?;
    assert_eq!(fixture.pending(&fixture.bound).await?, ["ev_old"]);
    assert_eq!(fixture.wake.wake(AGENT, &notice("ev_new")).await?, woken(1));
    fixture.taken().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_pending_prompt_keeps_no_session_from_its_wake() -> TestResult {
    let fixture = Fixture::start(Drive::Never).await?;
    let (session, event) = (fixture.bound.clone(), fixture.app.mint_event()?);
    let input: MessageId = "msg_large_pending".parse()?;
    let text = "x".repeat(300 * 1024);
    fixture
        .app
        .inbox_gateway()
        .exclusive(move |inbox| {
            inbox.admit(grapt_session::inbox::AdmitRequest {
                event_id: &event,
                session: &session,
                input: &input,
                text: &text,
                delivery: DeliveryMode::Queue,
                resume: false,
                created_ms: 1,
            })
        })
        .await??;
    assert_eq!(fixture.wake.wake(AGENT, &notice("ev_one")).await?, woken(1));
    fixture.seq(input_for(&fixture.bound, "ev_one")?).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wake_refused_for_want_of_capacity_fails_the_notice_to_be_retried() -> TestResult {
    let fixture = Fixture::start(Drive::Now).await?;
    let mut full = Vec::new();
    while let Some(reservation) = fixture.app.reserve_prompt_slot() {
        full.push(reservation);
    }
    assert!(fixture.wake.wake(AGENT, &notice("ev_one")).await.is_err());
    drop(full);
    assert_eq!(fixture.wake.wake(AGENT, &notice("ev_one")).await?, woken(1));
    fixture.taken().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_waiting_for_its_provider_wakes_once_it_connects() -> TestResult {
    let fixture = Fixture::start(Drive::OnceConnected).await?;
    assert_eq!(fixture.wake.wake(AGENT, &notice("ev_one")).await?, woken(1));
    fixture.taken().await
}

/// Wait until `wake` holds no live wake for `session`.
async fn freed(wake: &MailWake, session: &SessionId) -> TestResult {
    for _ in 0..500 {
        if let Some(claim) = wake.custody.claim(session, &notice("ev_probe")) {
            drop(claim);
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Err("the Session's mail wake stayed live".into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mail_wake_under_a_hold_takes_no_queued_human_input() -> TestResult {
    let fixture = Fixture::start(Drive::Now).await?;
    let wake = input_for(&fixture.bound, "ev_old")?;
    let leftover = |resume| Synthetic {
        session: fixture.bound.clone(),
        input: wake.clone(),
        text: TEXT.to_owned(),
        description: Some(DESCRIPTION.to_owned()),
        metadata: Some(json!({ MARK: "ev_old" })),
        delivery: DeliveryMode::Steer,
        resume,
        admission: SyntheticAdmission::Ordinary,
    };
    let principal = fixture.principal.clone();
    let admitted = fixture
        .app
        .schedule_synthetic(principal, leftover(false))
        .await;
    admitted.map_err(|error| error.to_string())?;
    let queued = queue_human(&fixture, "msg_queued_human").await?;
    let (app, session) = (Arc::clone(&fixture.app), fixture.bound.clone());
    tokio::task::spawn_blocking(move || app.hold_after_stop_for_test(&session)).await??;
    // The wake admitted before the stop is driven now, as a retry would.
    let principal = fixture.principal.clone();
    let driven = fixture
        .app
        .schedule_synthetic(principal, leftover(true))
        .await;
    let (_, scheduled) = driven.map_err(|error| error.to_string())?;
    let scheduled = scheduled.ok_or("the held wake was not driven")?;
    // Closed either way once its task is done.
    let _closed = tokio::time::timeout(Duration::from_secs(10), scheduled.ended).await?;
    let session = fixture.bound.clone();
    let (pending, hold) = fixture
        .app
        .inbox_gateway()
        .exclusive(move |inbox| {
            Ok::<_, grapt_session::inbox::InboxError>((
                inbox.pending_inputs(&session)?,
                inbox.native_mail_hold(&session)?,
            ))
        })
        .await??;
    assert!(pending.iter().any(|input| input.input == queued));
    assert!(hold.is_some(), "the hold was lifted");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_parked_wake_that_never_runs_is_owed_again() -> TestResult {
    let mut fixture = Fixture::start(Drive::Never).await?;
    assert_eq!(fixture.wake.wake(AGENT, &notice("ev_1")).await?, woken(1));
    // Its task is dropped unrun, as a driver that stops does.
    drop(fixture.idle.take());
    let redrive = tokio::time::timeout(Duration::from_secs(10), fixture.wake.custody.redrive());
    let redrive = redrive.await?;
    assert_eq!(redrive.notice, notice("ev_1"));
    assert!(redrive.refused.is_some());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_waiting_work_keeps_no_mail_wake_live_after_its_own_ends() -> TestResult {
    let fixture = Fixture::start(Drive::Now).await?;
    // Another owner waits on the Session throughout.
    let workspace = fixture.root.path().to_path_buf();
    let _waiting = fixture
        .app
        .reserve_wake_slot_for_workspace(&fixture.bound, &workspace)?;
    assert_eq!(fixture.wake.wake(AGENT, &notice("ev_1")).await?, woken(1));
    fixture.taken().await?;
    freed(&fixture.wake, &fixture.bound).await
}

/// Admit queued human work on the bound Session, without running it.
async fn queue_human(fixture: &Fixture, id: &str) -> TestResult<MessageId> {
    let (session, event) = (fixture.bound.clone(), fixture.app.mint_event()?);
    let queued: MessageId = id.parse()?;
    let human = queued.clone();
    fixture
        .app
        .inbox_gateway()
        .exclusive(move |inbox| {
            inbox.admit(grapt_session::inbox::AdmitRequest {
                event_id: &event,
                session: &session,
                input: &human,
                text: "queued human work",
                delivery: DeliveryMode::Queue,
                resume: false,
                created_ms: 1,
            })
        })
        .await??;
    Ok(queued)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mail_wake_ends_with_its_own_turn_and_leaves_queued_work_alone() -> TestResult {
    let fixture = Fixture::start(Drive::Now).await?;
    let queued = queue_human(&fixture, "msg_queued_after_mail").await?;
    assert_eq!(fixture.wake.wake(AGENT, &notice("ev_1")).await?, woken(1));
    fixture.taken().await?;
    freed(&fixture.wake, &fixture.bound).await?;
    let session = fixture.bound.clone();
    let pending = fixture
        .app
        .inbox_gateway()
        .exclusive(move |inbox| inbox.pending_inputs(&session))
        .await??;
    assert!(pending.iter().any(|input| input.input == queued));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closed_last_window_leaves_the_session_held_against_mail() -> TestResult {
    let fixture = Fixture::start(Drive::Now).await?;
    fixture.app.close_after_last_window(&fixture.bound).await;
    let held = Woken {
        held: 1,
        ..Woken::default()
    };
    assert_eq!(fixture.wake.wake(AGENT, &notice("ev_1")).await?, held);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_session_answers_held_even_with_no_capacity_left() -> TestResult {
    let fixture = Fixture::start(Drive::Now).await?;
    let (app, session) = (Arc::clone(&fixture.app), fixture.bound.clone());
    tokio::task::spawn_blocking(move || app.hold_after_stop_for_test(&session)).await??;
    let mut full = Vec::new();
    while let Some(reservation) = fixture.app.reserve_prompt_slot() {
        full.push(reservation);
    }
    let held = Woken {
        held: 1,
        ..Woken::default()
    };
    assert_eq!(fixture.wake.wake(AGENT, &notice("ev_1")).await?, held);
    Ok(())
}
