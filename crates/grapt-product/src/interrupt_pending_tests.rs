//! A stop naming one input stops only that input's own work: a stale, repeated,
//! unknown or foreign input id never reaches the run another client started.
use super::*;
use crate::undo_route::route_capacity_tests::host_principal;
use crate::wire_dto::decode;
use grapt_types::{ExecutionId, MessageId};
use serde_json::json;
use std::time::Duration;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn admit_queued(app: &ServerApplication, session: &SessionId, input: &MessageId) -> TestResult {
    let event: grapt_types::EventId = format!("evt_admit_{}", input.as_str()).parse()?;
    let (session, input) = (session.clone(), input.clone());
    app.on_writer(move |inbox| {
        inbox.admit(grapt_session::inbox::AdmitRequest {
            event_id: &event,
            session: &session,
            input: &input,
            text: "queued behind another client's run",
            delivery: grapt_types::DeliveryMode::Queue,
            resume: false,
            created_ms: 1,
        })
    })??;
    Ok(())
}

fn head(app: &ServerApplication, session: &SessionId) -> Result<u64, Box<dyn std::error::Error>> {
    let session = session.clone();
    let head = app.on_writer(move |inbox| {
        grapt_store::session_event_queries::bounds::head(inbox.store(), &session)
    })??;
    Ok(head.map_or(0, |seq| seq.value()))
}

fn stop_holds(app: &ServerApplication) -> Result<i64, Box<dyn std::error::Error>> {
    Ok(app.on_writer(|inbox| {
        inbox.store().connection().query_row(
            "SELECT COUNT(*) FROM event WHERE id LIKE 'evt_native_pause_%'",
            [],
            |row| row.get::<_, i64>(0),
        )
    })??)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_naming_an_input_reaches_only_the_run_that_took_it() -> TestResult {
    let root = tempfile::tempdir()?;
    let store = grapt_store::EventStore::open(&root.path().join("stop.sqlite3"), "stop")?;
    let (app, mut driver) = crate::application::test_provider::open(
        root.path(),
        store,
        &crate::production::tests::projection_target()?,
        crate::application::event_hub()?,
        crate::plugin_runtime::PluginRuntime::empty(),
    )?;
    let (stop_driver, stopped) = tokio::sync::oneshot::channel::<()>();
    let driving =
        tokio::spawn(async move { driver.run_until(async move { drop(stopped.await) }).await });
    let workspace = root.path().to_str().ok_or("workspace path")?.to_owned();
    let seed = |title: &str| {
        grapt_session::SessionSeed::new(
            app.catalog_snapshot().project.clone(),
            workspace.clone(),
            title,
        )
    };
    let session = app.create_session_record(&seed("input stop fixture")?)?;
    let elsewhere = app.create_session_record(&seed("another session")?)?;
    let principal = host_principal(root.path(), &app)?;
    let stop = |target: &SessionId, input: &str| {
        let wire = WireId::parse(target.as_str().to_owned()).ok_or("session wire id");
        let body = decode(json!({"resumePending": true, "inputID": input}));
        let app = std::sync::Arc::clone(&app);
        let principal = principal.clone();
        async move {
            let wire = wire.map_err(str::to_owned)?;
            let body = body.map_err(|error| error.to_string())?;
            app.interrupt_with_pending(principal, wire, body)
                .await
                .map(|_| ())
                .map_err(|error| format!("{error:?}"))
        }
    };

    // An earlier run took this input and has ended.
    let finished: MessageId = "msg_stop_finished".parse()?;
    crate::continuation::promote_test_input(&app.inbox_gateway(), &session, &finished, "done")?;
    // Another client's run is active now; nothing it promotes is below its floor.
    let run = ExecutionId::new("exe_another_client").ok_or("execution id")?;
    let active = app.executor.active_registry();
    let guard = active.register(session.clone(), run.clone(), 4)?;
    active.bind_history_floor(&session, &run, head(&app, &session)?);
    let (preparing, cancelled) = active.prepare(session.clone());
    let queued: MessageId = "msg_stop_queued".parse()?;
    admit_queued(&app, &session, &queued)?;
    let reconciles = || app.hub.reconcile_counts().unpublished_advisory_notice;
    let before = reconciles();

    stop(&session, queued.as_str()).await?;
    assert!(
        app.on_writer({
            let session = session.clone();
            move |inbox| inbox.pending_inputs(&session)
        })??
        .is_empty(),
        "the queued input was not withdrawn"
    );
    assert_eq!(
        reconciles(),
        before,
        "a withdrawal ended every client's stream instead of cueing its own Session"
    );
    for (target, input, case) in [
        (&session, queued.as_str(), "already withdrawn"),
        (&session, finished.as_str(), "taken by a run that has ended"),
        (&session, "msg_stop_unknown", "never admitted (now barred)"),
        (&elsewhere, queued.as_str(), "another Session's"),
    ] {
        stop(target, input).await?;
        assert!(
            !*cancelled.borrow(),
            "a stop naming an input {case} interrupted another client's run"
        );
    }
    assert_eq!(reconciles(), before, "a no-op stop ended a stream");
    assert_eq!(
        stop_holds(&app)?,
        0,
        "a stop that named no run of its own still stopped the Session"
    );

    // An input that raced into this run's promotion stops this run.
    let raced: MessageId = "msg_stop_raced".parse()?;
    crate::continuation::promote_test_input(&app.inbox_gateway(), &session, &raced, "raced")?;
    let route = tokio::spawn(stop(&session, raced.as_str()));
    let mut signal = cancelled.clone();
    tokio::time::timeout(Duration::from_secs(5), signal.wait_for(|stop| *stop)).await??;
    drop((preparing, guard));
    drop(tokio::time::timeout(Duration::from_secs(10), route).await?);
    stop_driver.send(()).map_err(|()| "driver ended early")?;
    drop(tokio::time::timeout(Duration::from_secs(20), driving).await?);
    Ok(())
}

type Decided = Box<dyn FnOnce() + Send>;
static DECIDING: std::sync::Mutex<Vec<(SessionId, Decided)>> = std::sync::Mutex::new(Vec::new());

pub(super) fn decided(session: &SessionId) {
    let hook = DECIDING.lock().ok().and_then(|mut h| {
        let i = h.iter().position(|(t, _)| t == session)?;
        Some(h.remove(i).1)
    });
    if let Some(hook) = hook {
        hook();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_stop_of_an_answered_input_leaves_the_turn_a_later_input_joined() -> TestResult {
    let f = Fixture::open("superseded")?;
    let run = ExecutionId::new("exe_shared_run").ok_or("execution id")?;
    let active = f.app.executor.active_registry();
    let guard = active.register(f.a.clone(), run.clone(), 4)?;
    active.bind_history_floor(&f.a, &run, head(&f.app, &f.a)?);
    let (prep, cancelled) = active.prepare(f.a.clone());
    let (a, b): (MessageId, MessageId) = ("msg_shared_a".parse()?, "msg_shared_b".parse()?);
    for (id, text) in [(&a, "answered"), (&b, "joined")] {
        crate::continuation::promote_test_input(&f.app.inbox_gateway(), &f.a, id, text)?;
    }
    f.stop(&f.a, a.as_str()).await?;
    assert!(!*cancelled.borrow(), "late stop interrupted joined turn");
    assert_eq!(stop_holds(&f.app)?, 0, "late stop held the session");
    drop((prep, guard));
    // A promotion queued on the writer behind the stop's decision finds the
    // run stopping: the later input stays pending for the run after it.
    let run = ExecutionId::new("exe_interleaved_run").ok_or("execution id")?;
    let guard = active.register(f.b.clone(), run.clone(), 4)?;
    active.bind_history_floor(&f.b, &run, head(&f.app, &f.b)?);
    let (prep, cancelled) = active.prepare(f.b.clone());
    let (a, b): (MessageId, MessageId) = ("msg_inter_a".parse()?, "msg_inter_b".parse()?);
    crate::continuation::promote_test_input(&f.app.inbox_gateway(), &f.b, &a, "answered")?;
    admit_queued(&f.app, &f.b, &b)?;
    let (app, owner) = (std::sync::Arc::clone(&f.app), f.b.clone());
    let (tx, rx) = std::sync::mpsc::channel();
    let hook: Decided = Box::new(move || {
        drop(tx.send(std::thread::spawn(move || {
            promote_unless_stopped(&app, &owner)
        })));
    });
    DECIDING
        .lock()
        .map_err(|_| "hook lock")?
        .push((f.b.clone(), hook));
    let mut sig = cancelled.clone();
    tokio::select! {
        stopped = f.stop(&f.b, a.as_str()) => stopped?,
        w = tokio::time::timeout(Duration::from_secs(5), sig.wait_for(|s| *s)) => drop(w??),
    }
    let promoting = rx.recv_timeout(Duration::from_secs(5))?;
    let promoted = promoting.join().map_err(|_| "promotion panicked")??;
    assert!(*cancelled.borrow(), "owning input was not stopped");
    assert!(!promoted, "a later input was promoted into the stopped run");
    assert_eq!(f.pending(&f.b)?, 1, "the later input left pending storage");
    drop((prep, guard));
    f.close().await
}

/// One idle promotion as a drain that took input makes it, fence included.
fn promote_unless_stopped(
    app: &std::sync::Arc<ServerApplication>,
    session: &SessionId,
) -> Result<bool, String> {
    let (fence, session) = (std::sync::Arc::clone(app), session.clone());
    app.on_writer(move |inbox| {
        if !fence
            .executor
            .active_registry()
            .admits_input(&session, true)
        {
            return Ok(false);
        }
        let event: grapt_types::EventId = "evt_promote_after_stop"
            .parse()
            .map_err(|error: grapt_types::IdError| error.to_string())?;
        inbox
            .promote_next(
                &session,
                grapt_session::inbox::PromoteScope::InputAtIdle,
                &mut || event.clone(),
                1,
            )
            .map(|promoted| promoted.is_some())
            .map_err(|error| error.to_string())
    })?
}

/// The application, its driver and two Sessions, A and B.
struct Fixture {
    _root: tempfile::TempDir,
    app: std::sync::Arc<ServerApplication>,
    principal: SealedPrincipal,
    a: SessionId,
    b: SessionId,
    stop_driver: tokio::sync::oneshot::Sender<()>,
    driving: tokio::task::JoinHandle<()>,
}

impl Fixture {
    fn open(label: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let store = grapt_store::EventStore::open(&root.path().join("stop.sqlite3"), label)?;
        let (app, mut driver) = crate::application::test_provider::open(
            root.path(),
            store,
            &crate::production::tests::projection_target()?,
            crate::application::event_hub()?,
            crate::plugin_runtime::PluginRuntime::empty(),
        )?;
        let (stop_driver, stopped) = tokio::sync::oneshot::channel::<()>();
        let driving = tokio::spawn(async move {
            drop(driver.run_until(async move { drop(stopped.await) }).await);
        });
        let workspace = root.path().to_str().ok_or("workspace path")?.to_owned();
        let seed = |title: &str| {
            grapt_session::SessionSeed::new(
                app.catalog_snapshot().project.clone(),
                workspace.clone(),
                title,
            )
        };
        let a = app.create_session_record(&seed("session A")?)?;
        let b = app.create_session_record(&seed("session B")?)?;
        let principal = host_principal(root.path(), &app)?;
        Ok(Self {
            _root: root,
            app,
            principal,
            a,
            b,
            stop_driver,
            driving,
        })
    }

    async fn stop(&self, target: &SessionId, input: &str) -> Result<(), String> {
        let wire = WireId::parse(target.as_str().to_owned()).ok_or("session wire id")?;
        let body = decode(json!({"resumePending": true, "inputID": input}))
            .map_err(|error| error.to_string())?;
        self.app
            .interrupt_with_pending(self.principal.clone(), wire, body)
            .await
            .map(|_| ())
            .map_err(|error| format!("{error:?}"))
    }

    fn pending(&self, session: &SessionId) -> Result<usize, Box<dyn std::error::Error>> {
        let session = session.clone();
        Ok(self
            .app
            .on_writer(move |inbox| inbox.pending_inputs(&session))??
            .len())
    }

    async fn close(self) -> TestResult {
        self.stop_driver
            .send(())
            .map_err(|()| "driver ended early")?;
        drop(tokio::time::timeout(Duration::from_secs(20), self.driving).await?);
        Ok(())
    }
}

/// Reads `stream` until one SSE frame holds every needle.
async fn read_frame(
    stream: &mut tokio::net::TcpStream,
    seen: &mut Vec<u8>,
    needles: &[&str],
) -> Result<String, Box<dyn std::error::Error>> {
    use tokio::io::AsyncReadExt as _;
    loop {
        let text = String::from_utf8_lossy(seen).into_owned();
        if let Some(end) = text.rfind("\n\n") {
            let frames = &text[..end];
            if let Some(frame) = frames
                .split("\n\n")
                .find(|frame| needles.iter().all(|needle| frame.contains(needle)))
            {
                let frame = frame.to_owned();
                seen.drain(..end + 2);
                return Ok(frame);
            }
        }
        let mut chunk = [0; 4096];
        let count = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk)).await??;
        if count == 0 {
            return Err(format!("the stream ended before a frame with {needles:?}").into());
        }
        seen.extend_from_slice(&chunk[..count]);
    }
}

/// Withdrawing a queued input in Session A cues A's viewers with A's own
/// status frame and ends no stream: the approver stream that keeps Session
/// B's pending tool approvals alive stays connected and keeps serving B.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_withdrawal_cues_its_own_session_and_keeps_another_sessions_approver() -> TestResult {
    let fixture = Fixture::open("cue")?;
    let (_host, mut approver) =
        crate::application::session_config::tests::ingress::form_approver(&fixture.app.hub).await?;
    let mut seen = Vec::new();
    read_frame(&mut approver, &mut seen, &["server.connected"]).await?;
    let before = fixture.app.hub.reconcile_counts();

    let queued: MessageId = "msg_cue_queued_in_a".parse()?;
    admit_queued(&fixture.app, &fixture.a, &queued)?;
    fixture.stop(&fixture.a, queued.as_str()).await?;
    assert_eq!(
        fixture.pending(&fixture.a)?,
        0,
        "A's input was not withdrawn"
    );
    let cue = read_frame(
        &mut approver,
        &mut seen,
        &["session.status", fixture.a.as_str()],
    )
    .await?;
    assert!(
        !cue.contains(fixture.b.as_str()),
        "A's withdrawal cued another Session: {cue}"
    );
    let after = fixture.app.hub.reconcile_counts();
    assert_eq!(
        (
            after.unpublished_advisory_notice,
            after.unrepresentable_frame,
            after.projection_failure
        ),
        (
            before.unpublished_advisory_notice,
            before.unrepresentable_frame,
            before.projection_failure
        ),
        "a withdrawal ended streams: every Session's pending approvals would be lost"
    );

    // The same approver stream still serves Session B.
    let theirs: MessageId = "msg_cue_queued_in_b".parse()?;
    admit_queued(&fixture.app, &fixture.b, &theirs)?;
    fixture.stop(&fixture.b, theirs.as_str()).await?;
    read_frame(
        &mut approver,
        &mut seen,
        &["session.status", fixture.b.as_str()],
    )
    .await?;
    fixture.close().await
}

/// A cancel's stop can reach the service before the prompt it cancels, still
/// in transit. The stop bars the client's own id in that Session, so the
/// prompt, admitted late, is refused: it never queues and never runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_that_arrives_after_its_own_stop_never_runs() -> TestResult {
    let fixture = Fixture::open("delayed")?;
    let delayed: MessageId = "msg_stop_before_admission".parse()?;
    fixture.stop(&fixture.a, delayed.as_str()).await?;
    let late = admit_queued(&fixture.app, &fixture.a, &delayed);
    assert!(
        late.as_ref()
            .is_err_and(|error| error.to_string().contains("stopped before it was admitted")),
        "a prompt admitted after its stop was accepted: {late:?}"
    );
    assert_eq!(fixture.pending(&fixture.a)?, 0, "the late prompt queued");
    let session = fixture.a.clone();
    let history = fixture
        .app
        .on_writer(move |inbox| inbox.promoted_messages(&session, 10))??;
    assert!(history.is_empty(), "the late prompt reached history");
    fixture.close().await
}

/// Only a stop whose run already ended (or was succeeded) is a stale race;
/// every other refusal is the stop's own failure and is reported.
#[test]
fn only_a_target_that_ended_counts_as_a_stale_stop() {
    use crate::session_status::ActiveExecutionError;
    use wake_custody::{StopAdmissionError, WakeError};
    assert!(target_ended(&StopAdmissionError::Interrupt(
        StopRequestError::Interrupt(ActiveExecutionError::OwnerMissingOrChanged)
    )));
    assert!(target_ended(&StopAdmissionError::Custody(
        WakeError::ExecutionChanged
    )));
    for real in [
        StopAdmissionError::Custody(WakeError::SessionCapacity),
        StopAdmissionError::Custody(WakeError::PromptDuringStop),
        StopAdmissionError::Interrupt(StopRequestError::Interrupt(ActiveExecutionError::Capacity)),
    ] {
        assert!(
            !target_ended(&real),
            "a real stop failure was hidden: {real}"
        );
    }
}

/// The stop has held the Session and waits for its run to end. A question the
/// run still asked, answered in that time, does not undo the stop: the Session
/// is held when the stop is done, and the answer waits for the next prompt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_while_a_stop_settles_leaves_the_session_held() -> TestResult {
    use grapt_store::form::{service::FormPresentation, FormService};
    let f = Fixture::open("late-answer")?;
    // The stop waits for the run's owner to settle, as for a cut short call.
    let owner = f.app.coordination.wake_slots.reserve(&f.a)?;
    let run = ExecutionId::new("exe_stopping").ok_or("execution id")?;
    let active = f.app.executor.active_registry();
    let guard = active.register(f.a.clone(), run.clone(), 4)?;
    active.bind_history_floor(&f.a, &run, head(&f.app, &f.a)?);
    let (prep, cancelled) = active.prepare(f.a.clone());
    let held = |session: &SessionId| {
        let session = session.clone();
        f.app
            .on_writer(move |inbox| inbox.native_mail_hold(&session))
    };
    let wire = WireId::parse(f.a.as_str().to_owned()).ok_or("session wire id")?;
    let stopping = f
        .app
        .interrupt_with_pending(f.principal.clone(), wire, decode(json!({}))?);
    let meanwhile = async {
        let mut cancelled = cancelled.clone();
        cancelled.wait_for(|stop| *stop).await?;
        while held(&f.a)??.is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let question: grapt_types::FormId = "frm_late".parse()?;
        let (session, form) = (f.a.clone(), question.clone());
        f.app.on_writer(move |inbox| {
            FormService::create_presented_on(
                inbox.store_mut(),
                &"evt_late_question"
                    .parse()
                    .unwrap_or_else(|_| panic!("event id")),
                &form,
                &session,
                FormPresentation {
                    title: "Question",
                    fields: &json!([{"key":"color","type":"string","required":true}]),
                    metadata: Some(&json!({"kind":"request_user_input","delivery":"async"})),
                },
                1,
            )
        })??;
        let answer = decode(json!({"answer":{"color":"Red"}}))?;
        crate::form::reply(&f.app, f.a.clone(), question, answer)
            .map_err(|error| format!("{error:?}"))?;
        assert!(held(&f.a)??.is_none(), "an answer lifts an earlier stop");
        drop((prep, guard));
        drop(owner);
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let (stopped, answered) = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(stopping, meanwhile)
    })
    .await?;
    answered?;
    stopped.map_err(|error| format!("{error:?}"))?;
    assert!(held(&f.a)??.is_some(), "the answer undid the stop");
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(f.pending(&f.a)?, 1, "the held answer was read or lost");
    f.close().await
}
