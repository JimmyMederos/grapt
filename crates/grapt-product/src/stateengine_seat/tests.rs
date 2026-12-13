use super::config::from_documents;
use super::publisher::{Body, Command, Desired, Publisher, SeatHost, SeatSession, SeatTurn};
use super::turns::{Report, Tracker};
use crate::catalog_config::{documents_in, CatalogEnvironment};
use grapt_api::DogfoodEventSubscription;
use grapt_stateengine_ipc::{Activity, AgentId, AgentSelector, SessionId, Sha256Hex};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn frame(kind: &str, data: serde_json::Value) -> Vec<u8> {
    let event = json!({"type": kind, "id": "evt_fixture", "created": 1500.0, "data": data});
    format!("id: evt_fixture\ndata: {event}\n\n").into_bytes()
}

fn status(session: &str, state: &str) -> Vec<u8> {
    frame(
        "session.status",
        json!({"sessionID": session, "status": {"type": state}}),
    )
}

fn text(session: &str, text: &str) -> Vec<u8> {
    frame(
        "session.text.ended",
        json!({"sessionID": session, "assistantMessageID": "msg_fixture", "text": text}),
    )
}

fn execution(kind: &str, session: &str, execution: &str) -> Vec<u8> {
    frame(
        &format!("session.execution.{kind}"),
        json!({"sessionID": session, "executionID": execution}),
    )
}

#[test]
fn only_the_users_own_documents_name_a_seat() -> TestResult {
    let root = tempfile::tempdir()?;
    let environment = CatalogEnvironment::isolated(root.path());
    let (service, config) = (root.path().join("service"), root.path().join("config"));
    std::fs::create_dir_all(&service)?;
    std::fs::create_dir_all(&config)?;
    let seat = || -> TestResult<_> { Ok(from_documents(&documents_in(&environment)?)?) };
    // No declaration: a standalone service starts nothing.
    assert_eq!(seat()?, None);
    let state = root.path().join("state");
    let declared = |home: &str, agent: &str| {
        json!({"stateengine_seat": {"home": home, "binary": state.join("se"),
            "project": "prj_fixture", "agent": agent}})
        .to_string()
    };
    let home = state.to_string_lossy();
    std::fs::write(service.join("grapt.json"), declared(&home, "agent-fixture"))?;
    std::fs::write(config.join("grapt.json"), declared(&home, "ag_fixture"))?;
    let config_seat = seat()?.ok_or("the user's seat was not read")?;
    assert_eq!(
        config_seat.agent,
        AgentSelector::Id(AgentId("ag_fixture".into()))
    );
    // A relative home is refused.
    std::fs::write(
        config.join("grapt.json"),
        declared("state", "agent-fixture"),
    )?;
    assert!(seat().is_err());
    std::fs::remove_file(config.join("grapt.json"))?;
    assert!(seat()?.is_some());
    // A profile inside a repository holds the repository's authority.
    std::fs::create_dir(root.path().join(".git"))?;
    assert!(seat().is_err());
    Ok(())
}

#[test]
fn the_seat_is_busy_while_any_session_is_and_a_seen_execution_is_one_turn() {
    let mut tracker = Tracker::default();
    let reports: Vec<_> = [
        status("ses_a", "busy"),
        status("ses_b", "busy"),
        execution("started", "ses_a", "exe_a"),
        text("ses_a", "first"),
        text("ses_a", "second"),
        execution("succeeded", "ses_a", "exe_a"),
        status("ses_a", "idle"),
        execution("started", "ses_b", "exe_b"),
        text("ses_b", "abandoned"),
        execution("interrupted", "ses_b", "exe_b"),
        // After a gap: no start was seen, so this text is not the whole turn.
        text("ses_b", "suffix"),
        execution("succeeded", "ses_b", "exe_c"),
        // A start for another execution never completes this one.
        execution("started", "ses_b", "exe_d"),
        text("ses_b", "other"),
        execution("succeeded", "ses_b", "exe_e"),
        status("ses_b", "idle"),
        status("ses_c", "busy"),
    ]
    .iter()
    .filter_map(|frame| tracker.observe(frame))
    .collect();
    // A feed that ends while a session is busy says so once.
    assert_eq!(tracker.activity(), Activity::Busy);
    let body = "first\n\nsecond";
    let turn = SeatTurn {
        conversation: "ses_a".into(),
        vendor_turn: "exe_a".into(),
        occurred_at_us: 1_500_000,
        provider: String::new(),
        model: String::new(),
        body: Body::Whole(body.into()),
        digest: Sha256Hex(Sha256::digest(body).into()),
    };
    assert_eq!(
        reports,
        [
            Report::Activity(Activity::Busy),
            Report::Turn(turn),
            Report::Activity(Activity::Idle),
            Report::Activity(Activity::Busy),
        ]
    );
}

#[test]
fn an_elided_slice_beside_others_publishes_no_guessed_digest() {
    let mut tracker = Tracker::default();
    let elided = frame(
        "session.text.ended",
        json!({"sessionID": "ses_a", "text": "", "textBytes": 9, "textSha256": "ab".repeat(32)}),
    );
    let started = execution("started", "ses_a", "exe_a");
    let succeeded = execution("succeeded", "ses_a", "exe_a");
    let reports: Vec<_> = [started, text("ses_a", "kept"), elided, succeeded]
        .iter()
        .filter_map(|frame| tracker.observe(frame))
        .collect();
    assert!(reports.is_empty(), "{reports:?}");
}

/// Answers like a host with one active external seat, opening a new seat
/// session on each report as a reconnected host would, or refuses like one
/// that is down.
#[derive(Default)]
struct Host {
    refused_reports: usize,
    refused_turns: usize,
    reports: Vec<Activity>,
    published: Vec<(SessionId, String)>,
}

impl SeatHost for Host {
    type Error = std::io::Error;

    async fn activity(&mut self, state: Activity) -> Result<SeatSession, Self::Error> {
        refuse(&mut self.refused_reports)?;
        self.reports.push(state);
        Ok(SeatSession {
            agent: AgentId("ag_fixture".into()),
            session: SessionId(format!("ses_seat_{}", self.reports.len())),
        })
    }

    async fn turn(&mut self, seat: &SeatSession, turn: &SeatTurn) -> Result<(), Self::Error> {
        refuse(&mut self.refused_turns)?;
        self.published
            .push((seat.session.clone(), turn.vendor_turn.clone()));
        Ok(())
    }
}

fn refuse(remaining: &mut usize) -> std::io::Result<()> {
    if *remaining == 0 {
        return Ok(());
    }
    *remaining -= 1;
    Err(std::io::Error::other("the StateEngine connection failed"))
}

fn turn(vendor: &str) -> Command {
    Command::Turn(SeatTurn {
        conversation: "ses_a".into(),
        vendor_turn: vendor.into(),
        occurred_at_us: 1,
        provider: "provider-fixture".into(),
        model: "model-fixture".into(),
        body: Body::Omitted(4),
        digest: Sha256Hex([0; 32]),
    })
}

#[tokio::test(start_paused = true)]
async fn a_refused_report_is_retried_until_the_host_holds_the_latest_state() {
    let desired = Arc::new(Desired::default());
    let mut publisher = Publisher::new(Host::default(), Arc::clone(&desired));
    // No state is known yet, so a turn has no seat session to go to.
    publisher.apply(turn("exe_lost")).await;
    desired.set(Activity::Busy);
    publisher.apply(Command::Reconcile).await;
    assert_eq!(publisher.retry_in(), None);
    publisher.apply(turn("exe_a")).await;
    // A dropped edge: idle was never queued, and the host refuses once.
    desired.set(Activity::Idle);
    publisher.host_mut().refused_reports = 1;
    publisher.apply(Command::Reconcile).await;
    assert_eq!(publisher.retry_in(), Some(Duration::from_secs(1)));
    publisher.apply(turn("exe_during_backoff")).await;
    assert_eq!(publisher.retry_in(), None);
    let host = publisher.host();
    assert_eq!(host.reports, [Activity::Busy, Activity::Idle]);
    assert_eq!(
        host.published,
        [
            (SessionId("ses_seat_1".into()), "exe_a".into()),
            (SessionId("ses_seat_2".into()), "exe_during_backoff".into()),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_failed_turn_is_published_on_a_freshly_reported_session() {
    let desired = Arc::new(Desired::default());
    let host = Host {
        refused_turns: 1,
        ..Host::default()
    };
    let mut publisher = Publisher::new(host, Arc::clone(&desired));
    desired.set(Activity::Busy);
    publisher.apply(turn("exe_a")).await;
    let host = publisher.host();
    assert_eq!(host.reports, [Activity::Busy, Activity::Busy]);
    assert_eq!(
        host.published,
        [(SessionId("ses_seat_2".into()), "exe_a".into())]
    );
}

/// A hub with one subscriber slot that restates `ses_hydrated` as busy.
fn busy_hub() -> Result<Arc<grapt_api::DogfoodEventHub>, Box<dyn std::error::Error>> {
    use grapt_api::wire::{
        DogfoodEvent, FiniteF64, LiveEvent, ServerConnectedEvent, SessionStatusData,
        SessionStatusInfo, SseLimitValues, SseLimits, WireId,
    };
    let limits = SseLimits::try_new(SseLimitValues {
        subscribers: 1,
        pending_events: 16,
        event_bytes: 65_536,
        frame_bytes: 65_536,
    })?;
    let connected = ServerConnectedEvent::new(WireId::parse("evt_connected".into()).ok_or("id")?);
    let hub = grapt_api::DogfoodEventHub::try_new(limits, connected)?;
    let busy = DogfoodEvent::SessionStatus(LiveEvent::new(
        WireId::parse("evt_hydrated".into()).ok_or("id")?,
        FiniteF64::try_new(1.0)?,
        SessionStatusData::new(
            WireId::parse("ses_hydrated".into()).ok_or("id")?,
            SessionStatusInfo::busy(),
        ),
    ));
    hub.install_status_hydrator(Box::new(move || vec![busy.clone()]));
    Ok(Arc::new(hub))
}

#[tokio::test]
async fn the_observer_restates_before_deciding_waits_for_room_and_stops_idle() -> TestResult {
    let hub = busy_hub()?;
    // The only slot is taken, so the observer waits for room.
    let held = hub.subscribe_host()?;
    let stop = Arc::new(super::Stop::default());
    let desired = Arc::new(Desired::default());
    let (commands, mut received) = tokio::sync::mpsc::channel(8);
    let observer = {
        let (hub, stop, desired) = (Arc::clone(&hub), Arc::clone(&stop), Arc::clone(&desired));
        std::thread::spawn(move || super::observe(&hub, &stop, &desired, &commands))
    };
    drop(held);
    let first = subscribed(&stop, None)?;
    hub.reconcile_because(
        grapt_api::wire::ReconcileReason::UnpublishedAdvisoryNotice,
        "fixture",
    );
    // A reconciliation ends the stream; the next subscription restates the
    // busy session before the seat's state is decided, so idle is never sent.
    subscribed(&stop, Some(&first))?;
    let wait = Duration::from_secs(10);
    for _ in 0..2 {
        assert_eq!(
            tokio::time::timeout(wait, received.recv()).await?,
            Some(Command::Reconcile)
        );
        assert_eq!(desired.get(), Some(Activity::Busy));
    }
    stop.stop();
    observer.join().map_err(|_| "the observer panicked")?;
    assert!(received.try_recv().is_err());
    assert_eq!(desired.get(), Some(Activity::Idle));
    Ok(())
}

#[test]
fn every_busy_session_is_restated_so_the_seat_stays_busy_past_the_idle_cap() -> TestResult {
    use crate::session_status::SessionStatusEmitter;
    let hub = crate::application::event_hub()?;
    let ids = Arc::new(grapt_store::OsRandomIds::seed()?);
    let emitter = Arc::new(SessionStatusEmitter::new(
        ids,
        Arc::new(grapt_store::SystemClock),
        Arc::clone(&hub),
    ));
    let sessions = (0..40)
        .map(|index| format!("ses_busy_{index:02}").parse())
        .collect::<Result<Vec<grapt_types::SessionId>, _>>()?;
    let (hydrating, listed) = (Arc::clone(&emitter), sessions.clone());
    hub.install_status_hydrator(Box::new(move || hydrating.hydrate(&listed)));
    let subscription = hub.subscribe_host()?;
    assert_eq!(subscription.hydration_frames(), 40);
    let mut tracker = Tracker::default();
    let read = |tracker: &mut Tracker, count: usize| -> Result<(), Box<dyn std::error::Error>> {
        for _ in 0..count {
            let frame = subscription.next_frame()?.ok_or("the feed ended")?;
            tracker.observe(&frame);
        }
        Ok(())
    };
    read(&mut tracker, 41)?;
    // The first 32 finish while eight are still running.
    for session in &sessions[..32] {
        emitter.publish_idle(session);
    }
    read(&mut tracker, 32)?;
    assert_eq!(tracker.activity(), Activity::Busy);
    for session in &sessions[32..] {
        emitter.publish_idle(session);
    }
    read(&mut tracker, 8)?;
    assert_eq!(tracker.activity(), Activity::Idle);
    Ok(())
}

#[test]
fn a_seat_whose_thread_will_not_end_stops_within_its_bound() -> TestResult {
    let (ending, ended) = std::sync::mpsc::channel::<()>();
    let (release, stuck) = std::sync::mpsc::channel::<()>();
    let thread = std::thread::spawn(move || {
        let _ending = ending;
        let _ = stuck.recv();
    });
    let seat = super::Seat {
        stop: Arc::new(super::Stop::default()),
        threads: vec![thread],
        ended,
    };
    // Returns after the bound although the thread is still running.
    drop(seat);
    release.send(())?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_directory_linked_out_of_a_repository_still_belongs_to_it() -> TestResult {
    let root = tempfile::tempdir()?;
    let mut environment = CatalogEnvironment::isolated(root.path());
    let (repo, outside) = (root.path().join("repo"), root.path().join("outside"));
    std::fs::create_dir_all(repo.join(".git"))?;
    std::fs::create_dir_all(&outside)?;
    std::fs::create_dir_all(root.path().join("service"))?;
    let declared = json!({"stateengine_seat": {"home": outside, "binary": outside.join("se"),
        "project": "prj_fixture", "agent": "agent-fixture"}});
    std::fs::write(outside.join("grapt.json"), declared.to_string())?;
    std::os::unix::fs::symlink(&outside, repo.join("link"))?;
    // Resolved, the file lies outside the checkout; as written, inside it.
    environment.config = repo.join("link");
    assert!(from_documents(&documents_in(&environment)?).is_err());
    environment.config = outside;
    assert!(from_documents(&documents_in(&environment)?)?.is_some());
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_linked_user_document_is_refused() -> TestResult {
    let root = tempfile::tempdir()?;
    let environment = CatalogEnvironment::isolated(root.path());
    std::fs::create_dir_all(root.path().join("service"))?;
    std::fs::create_dir_all(root.path().join("elsewhere"))?;
    let target = root.path().join("elsewhere/grapt.json");
    std::fs::write(&target, r#"{"stateengine_seat": {}}"#)?;
    std::os::unix::fs::symlink(&target, root.path().join("service/grapt.json"))?;
    assert!(documents_in(&environment).is_err());
    Ok(())
}

/// The observer's current subscription once it differs from `after`.
fn subscribed(
    stop: &super::Stop,
    after: Option<&Arc<DogfoodEventSubscription>>,
) -> Result<Arc<DogfoodEventSubscription>, String> {
    for _ in 0..10_000_000 {
        let state = stop.current();
        if let Some(current) = &*state {
            if after.is_none_or(|old| !Arc::ptr_eq(old, current)) {
                return Ok(Arc::clone(current));
            }
        }
        drop(state);
        std::thread::yield_now();
    }
    Err("the observer never subscribed".into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_the_seat_ends_the_mail_wait_at_once() -> TestResult {
    let stop = Arc::new(super::Stop::default());
    let waiting = Arc::clone(&stop);
    let mail = tokio::spawn(async move { waiting.until_stopped().await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!mail.is_finished(), "the mail wait ended before a stop");
    // Stopped from another thread, as dropping the seat does.
    let stopper = Arc::clone(&stop);
    std::thread::spawn(move || stopper.stop())
        .join()
        .map_err(|_| "the stopping thread panicked")?;
    tokio::time::timeout(Duration::from_secs(5), mail).await??;
    // A seat already stopping never starts waiting.
    tokio::time::timeout(Duration::from_millis(100), stop.until_stopped()).await?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn stopping_with_a_turn_in_flight_reconnects_to_report_idle() -> TestResult {
    use grapt_stateengine_ipc::ProjectId;
    use std::process::Stdio;
    use tokio::{
        io::{AsyncBufReadExt, BufReader},
        process::Command as Process,
        time::timeout,
    };

    // Re-execute in isolation to observe the publisher's process-wide diagnostics.
    const RECEIPT: &str = "GRAPT_TEST_FINAL_ACTIVITY_RECEIPT";
    let Ok(receipt) = std::env::var(RECEIPT) else {
        for receipt in ["idle", "busy"] {
            let output = timeout(
                Duration::from_secs(25),
                Process::new(std::env::current_exe()?)
                    .args([
                        "--exact",
                        "stateengine_seat::tests::stopping_with_a_turn_in_flight_reconnects_to_report_idle",
                        "--nocapture",
                    ])
                    .env(RECEIPT, receipt)
                    .kill_on_drop(true)
                    .output(),
            )
            .await??;
            let log = String::from_utf8(output.stderr)?;
            assert!(output.status.success(), "{receipt} receipt: {log}");
            assert!(
                log.contains("1 active turn(s) unconfirmed, 1 queued turn(s) not sent"),
                "{log}"
            );
            assert_eq!(
                log.contains("reason=final-idle-unconfirmed"),
                receipt == "busy",
                "{receipt} receipt: {log}"
            );
            if receipt == "busy" {
                assert!(log.contains("reported Busy for activity Idle"), "{log}");
            }
        }
        return Ok(());
    };

    let root = tempfile::tempdir_in("/tmp")?;
    let mut peer = Process::new("python3")
        .args([
            "-I",
            "-u",
            "-c",
            include_str!("../../tests/support/stateengine_seat_peer.py"),
        ])
        .arg(root.path())
        .arg(receipt)
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut witness = BufReader::new(peer.stdout.take().ok_or("peer stdout")?).lines();
    timeout(Duration::from_secs(20), async {
        assert_eq!(witness.next_line().await?.as_deref(), Some("ready"));
        let pid = peer.id().ok_or("peer pid")?;
        let (commands, received) = tokio::sync::mpsc::channel(2);
        let (ending, ended) = std::sync::mpsc::channel();
        let stop = Arc::new(super::Stop::default());
        let desired = Arc::new(Desired::default());
        desired.set(Activity::Busy);
        let worker = super::spawn_publisher(
            tokio::runtime::Handle::current(),
            super::SeatConfig {
                home: root.path().to_owned(),
                binary: std::fs::read_link(format!("/proc/{pid}/exe"))?,
                project: ProjectId("prj_fixture".into()),
                agent: AgentSelector::Id(AgentId("ag_fixture".into())),
            },
            Arc::default(),
            desired,
            received,
            Arc::clone(&stop),
            ending,
        )?;
        commands.try_send(turn("exe_in_flight"))?;
        assert_eq!(witness.next_line().await?.as_deref(), Some("turn"));
        commands.try_send(turn("exe_queued"))?;
        stop.stop();
        assert_eq!(witness.next_line().await?.as_deref(), Some("idle"));
        assert!(peer.wait().await?.success());
        assert!(commands.is_closed());
        assert_eq!(commands.capacity(), 2);
        assert_eq!(
            ended.recv_timeout(Duration::from_secs(1)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        );
        worker.join().map_err(|_| "publisher panicked")?;
        TestResult::Ok(())
    })
    .await??;
    Ok(())
}

/// A stalled endpoint read must not hold the runtime's shutdown: the seat's
/// check runs on a detached thread, so dropping the runtime ends the service
/// while the read is still held. On the shared blocking pool the drop would
/// wait for the stalled read instead.
#[cfg(target_os = "linux")]
#[test]
fn a_stalled_endpoint_read_does_not_hold_the_runtime_shutdown() -> TestResult {
    let (root, binary) = stalled_seat_home()?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let (commands, received) = tokio::sync::mpsc::channel(2);
    let (ending, ended) = std::sync::mpsc::channel();
    let stop = Arc::new(super::Stop::default());
    let desired = Arc::new(Desired::default());
    desired.set(Activity::Busy);
    let worker = super::spawn_publisher(
        runtime.handle().clone(),
        seat_config(root.path(), &binary),
        Arc::default(),
        desired,
        received,
        Arc::clone(&stop),
        ending,
    )?;
    commands.try_send(turn("exe_stalled"))?;
    let stopping = tokio::time::Instant::now();
    stop.stop();
    // The canceled turn leaves an endpoint check blocked on the FIFO, yet the
    // publisher still ends within its budget while the read is held.
    assert_eq!(
        ended.recv_timeout(Duration::from_secs(8)),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
    );
    assert!(
        stopping.elapsed() >= Duration::from_secs(2),
        "the endpoint check did not hold the final Idle report"
    );
    worker.join().map_err(|_| "publisher panicked")?;

    let (shutdown, stopped) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        drop(runtime);
        let _ = shutdown.send(());
    });
    let bounded = stopped.recv_timeout(Duration::from_secs(2)).is_ok();
    // A writer's arrival ends the pending opens, so every held read finishes.
    std::fs::OpenOptions::new().write(true).open(&binary)?;
    assert!(
        bounded,
        "the runtime shutdown waited for a stalled seat read"
    );
    Ok(())
}

/// A home discovery accepts, with a FIFO where the pinned binary goes: the
/// endpoint check blocks reading it, and no writer ever arrives.
#[cfg(target_os = "linux")]
fn stalled_seat_home() -> TestResult<(tempfile::TempDir, std::path::PathBuf)> {
    use std::os::unix::fs::PermissionsExt;

    let private = std::fs::Permissions::from_mode(0o600);

    let root = tempfile::tempdir_in("/tmp")?;
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
    let address = root.path().join("se.sock");
    drop(std::os::unix::net::UnixListener::bind(&address)?);
    std::fs::write(root.path().join("credential"), [3; 32])?;
    std::fs::set_permissions(root.path().join("credential"), private.clone())?;
    std::fs::write(
        root.path().join("endpoint.json"),
        json!({"schema": 1, "generation": 1, "api": {"major": 1, "minor": 0},
            "kind": "standalone", "package_version": "0.1.0",
            "image_sha256": "ab".repeat(32),
            "epoch": {"generation": 1, "owner": {
                "pid": 1, "started": {"os": "linux", "start_ticks": 1},
                "machine": "fixture", "boot": "fixture",
                "executable": {"encoding": "unix_bytes", "units": b"/bin/true".to_vec()},
                "argv_sha256": "ab".repeat(32)}},
            "address": {"kind": "unix_socket", "path": {"encoding": "unix_bytes",
                "units": address.to_str().ok_or("the socket path is not UTF-8")?.as_bytes()}}})
        .to_string(),
    )?;
    std::fs::set_permissions(root.path().join("endpoint.json"), private.clone())?;
    let binary = root.path().join("host-binary");
    let made = std::process::Command::new("mkfifo").arg(&binary).status()?;
    assert!(made.success());
    Ok((root, binary))
}

#[cfg(target_os = "linux")]
fn seat_config(root: &std::path::Path, binary: &std::path::Path) -> super::SeatConfig {
    super::SeatConfig {
        home: root.to_owned(),
        binary: binary.to_owned(),
        project: grapt_stateengine_ipc::ProjectId("prj_fixture".into()),
        agent: AgentSelector::Id(AgentId("ag_fixture".into())),
    }
}

/// A timed-out endpoint check must not stack checks on the retries: while its
/// read is still held, later attempts fail at once instead of starting another
/// worker on the same stall, and once the read ends, a check runs and ends
/// again. Re-executed in isolation, so no other seat test holds the check.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn repeated_timed_out_endpoint_checks_do_not_stack_threads() -> TestResult {
    use super::ipc::IpcMailSource;
    use super::mail::Source;

    if std::env::var("GRAPT_TEST_ENDPOINT_BOUND_RUN").is_err() {
        let name =
            "stateengine_seat::tests::repeated_timed_out_endpoint_checks_do_not_stack_threads";
        let output = tokio::process::Command::new(std::env::current_exe()?)
            .args(["--exact", name])
            .env("GRAPT_TEST_ENDPOINT_BOUND_RUN", "1")
            .kill_on_drop(true)
            .output()
            .await?;
        let log = String::from_utf8(output.stderr)?;
        assert!(output.status.success(), "{log}");
        return Ok(());
    }
    let (root, binary) = stalled_seat_home()?;
    let agent = AgentId("ag_fixture".into());
    let mut source = IpcMailSource::new(seat_config(root.path(), &binary));
    // The first attempt times out with its read still held; each retry must
    // fail at once instead of stacking another blocked worker.
    let outcome = source.subscribe(&agent, None).await;
    let first = outcome.err().ok_or("answered")?;
    assert!(first.to_string().contains("did not answer"), "{first}");
    assert!(std::error::Error::source(&first)
        .is_some_and(|source| source.is::<tokio::time::error::Elapsed>()));
    for _ in 0..2 {
        let outcome = source.subscribe(&agent, None).await;
        let retry = outcome.err().ok_or("answered")?;
        assert!(retry.to_string().contains("still held"), "{retry}");
    }
    // A writer's arrival ends the held read, so the worker finishes and ends.
    std::fs::OpenOptions::new().write(true).open(&binary)?;
    std::fs::remove_file(&binary)?;
    std::fs::write(&binary, b"not the pinned image")?;
    // With the stall gone, a check runs to an answer again: this image is not
    // the pinned one, so the check ends in a refusal, not a hang.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let outcome = source.subscribe(&agent, None).await;
    let recovered = outcome.err().ok_or("answered")?;
    let diagnostic = recovered.to_string();
    let refused = diagnostic.contains("still held") || diagnostic.contains("did not answer");
    assert!(!refused, "{recovered}");
    Ok(())
}

/// The publisher and the mail subscription share one endpoint check. Two
/// connections opening at once must both get an answer: the second waits for
/// the first check instead of being refused as if it were a stalled one.
/// Re-executed in isolation, so no other seat test holds the check.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn concurrent_endpoint_checks_wait_for_each_other_instead_of_refusing() -> TestResult {
    use super::ipc::IpcMailSource;
    use super::mail::Source;

    if std::env::var("GRAPT_TEST_ENDPOINT_SHARED_RUN").is_err() {
        let name = "stateengine_seat::tests::concurrent_endpoint_checks_wait_for_each_other_instead_of_refusing";
        let output = tokio::process::Command::new(std::env::current_exe()?)
            .args(["--exact", name])
            .env("GRAPT_TEST_ENDPOINT_SHARED_RUN", "1")
            .kill_on_drop(true)
            .output()
            .await?;
        let log = String::from_utf8(output.stderr)?;
        assert!(output.status.success(), "{log}");
        return Ok(());
    }
    let (root, binary) = stalled_seat_home()?;
    // An image that answers at once, and is not the pinned one.
    std::fs::remove_file(&binary)?;
    std::fs::write(&binary, b"not the pinned image")?;
    let agent = AgentId("ag_fixture".into());
    let mut publisher = IpcMailSource::new(seat_config(root.path(), &binary));
    let mut mail = IpcMailSource::new(seat_config(root.path(), &binary));
    let (first, second) = tokio::join!(
        publisher.subscribe(&agent, None),
        mail.subscribe(&agent, None)
    );
    for outcome in [first, second] {
        let refused = outcome.err().ok_or("answered")?;
        let diagnostic = refused.to_string();
        assert!(
            !diagnostic.contains("still held") && !diagnostic.contains("did not answer"),
            "a concurrent check was refused instead of run: {refused}"
        );
    }
    Ok(())
}
