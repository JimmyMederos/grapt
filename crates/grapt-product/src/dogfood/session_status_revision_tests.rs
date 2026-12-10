//! A delayed owner observation cannot replace newer committed detail on the stream.
use super::*;
use crate::dogfood::session_status::SessionStatusEmitter;
use grapt_api::wire::{ServerConnectedEvent, SessionStatusInfo, SseLimitValues, SseLimits};
use grapt_session::service_state::{self, Action, Change, Reason, State};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn wait_state(reason: Reason) -> State {
    State::described(
        service_state::Kind::Waiting,
        reason,
        "Waiting for the current input request.",
        Some(Action::Wait),
    )
}

struct Fixture {
    session: SessionId,
    emitter: Arc<SessionStatusEmitter>,
    active: Arc<LiveActiveExecutions>,
    hub: Arc<DogfoodEventHub>,
    gateway: crate::dogfood::test_gateway::TestGateway,
    authorities: (Arc<SystemClock>, Arc<OsRandomIds>),
}

fn fixture() -> Result<Fixture> {
    let ids = Arc::new(OsRandomIds::seed()?);
    let clock = Arc::new(SystemClock);
    let limits = SseLimits::try_new(SseLimitValues {
        subscribers: 1,
        pending_events: 8,
        event_bytes: grapt_api::wire::MAX_SSE_EVENT_BYTES,
        frame_bytes: grapt_api::wire::MAX_SSE_FRAME_BYTES,
    })?;
    let hub = Arc::new(DogfoodEventHub::try_new(
        limits,
        ServerConnectedEvent::new(WireId::parse("evt_revision_fixture".into()).ok_or("event")?),
    )?);
    let gateway = crate::dogfood::test_gateway::TestGateway::start(
        grapt_store::EventStore::open_in_memory()?,
    )?;
    let directory = std::env::temp_dir();
    let directory = directory
        .to_str()
        .ok_or("fixture temporary directory is not UTF-8")?;
    let seed = grapt_session::SessionSeed::new(
        grapt_types::ProjectId::new("prj_revision").ok_or("project")?,
        directory,
        "revision fixture",
    )?;
    let (seed_clock, seed_ids) = (Arc::clone(&clock), Arc::clone(&ids));
    let session = gateway.on_writer(move |inbox| {
        let authorities = DeterministicAuthorities::new(&*seed_clock, &*seed_ids);
        SessionPorts::new(inbox, &authorities)
            .create(&seed)
            .map(|created| created.session)
    })??;
    let emitter = SessionStatusEmitter::journaled(&ids, &clock, &hub, &gateway.gateway());
    let active = Arc::new(LiveActiveExecutions::with_status(Arc::clone(&emitter)));
    Ok(Fixture {
        session,
        emitter,
        active,
        hub,
        gateway,
        authorities: (clock, ids),
    })
}

fn states(
    subscription: &grapt_api::wire::DogfoodEventSubscription,
) -> Result<Vec<serde_json::Value>> {
    subscription.cancel();
    let mut states = Vec::new();
    while let Some(frame) = subscription.next_frame()? {
        let text = std::str::from_utf8(&frame)?;
        if let Some(data) = text.lines().find_map(|line| line.strip_prefix("data: ")) {
            let event: serde_json::Value = serde_json::from_str(data)?;
            if let Some(state) = event.get("data").and_then(|data| data.get("state")) {
                states.push(state.clone());
            }
        }
    }
    Ok(states)
}

#[test]
fn a_delayed_status_offer_cannot_regress_same_owner_committed_revision() -> Result {
    let Fixture {
        session,
        emitter,
        active,
        hub,
        gateway: _gateway,
        ..
    } = fixture()?;
    let execution = ExecutionId::new("exe_revision_fixture").ok_or("execution")?;
    let owner = active.register(session.clone(), execution.clone(), 1)?;
    let subscription = hub.subscribe_host()?;
    let (committed, committed_rx) = std::sync::mpsc::sync_channel(1);
    let (release, release_rx) = std::sync::mpsc::sync_channel(1);
    let worker = {
        let (emitter, active, session, execution) = (
            Arc::clone(&emitter),
            Arc::clone(&active),
            session.clone(),
            execution.clone(),
        );
        std::thread::spawn(move || {
            let first = AtomicBool::new(true);
            emitter.observe_owned(
                &session,
                &execution,
                Change::Start,
                || Ok(Some(wait_state(Reason::Permission))),
                |_| Ok(true),
                |_| {},
                |snapshot| {
                    if first.swap(false, Ordering::SeqCst) {
                        assert!(
                            committed.send(()).is_ok(),
                            "observer did not receive the commit"
                        );
                        assert!(
                            release_rx.recv_timeout(Duration::from_secs(5)).is_ok(),
                            "observer did not release the delayed publisher"
                        );
                    }
                    active
                        .status_presentation(&session, snapshot)
                        .map_err(crate::dogfood::session_status::StatusError::Confirmation)
                },
            )
        })
    };
    committed_rx.recv_timeout(Duration::from_secs(5))?;
    emitter.observe_owned(
        &session,
        &execution,
        Change::Update,
        || Ok(Some(wait_state(Reason::Question))),
        |_| Ok(true),
        |_| {},
        |snapshot| {
            let presentation = active
                .status_presentation(&session, snapshot)
                .map_err(crate::dogfood::session_status::StatusError::Confirmation)?;
            assert_eq!(presentation.status, SessionStatusInfo::busy());
            Ok(presentation)
        },
    )?;
    release.send(())?;
    let _delayed_offer = worker
        .join()
        .map_err(|_| "delayed status producer panicked")?;
    let states = states(&subscription)?;
    drop(owner);
    assert!(
        !states.is_empty(),
        "no authoritative status reached the subscriber"
    );
    assert!(
        states
            .windows(2)
            .all(|pair| pair[0]["revision"].as_u64() <= pair[1]["revision"].as_u64()),
        "committed status revision regressed: {states:?}"
    );
    assert_eq!(
        states.last().and_then(|state| state["reason"].as_str()),
        Some("question"),
        "delayed permission status replaced the newer question state"
    );
    Ok(())
}

#[test]
fn no_newer_revision_commits_between_the_final_check_and_its_offer() -> Result {
    let Fixture {
        session,
        emitter,
        active,
        gateway,
        authorities,
        ..
    } = fixture()?;
    let execution = ExecutionId::new("exe_offer_fixture").ok_or("execution")?;
    let owner = active.register(session.clone(), execution.clone(), 1)?;
    let (calls, committed, stale) = (
        std::sync::atomic::AtomicUsize::new(0),
        Arc::new(AtomicBool::new(false)),
        AtomicBool::new(false),
    );
    let racer = Mutex::new(None);
    emitter.observe_owned(
        &session,
        &execution,
        Change::Start,
        || Ok(Some(wait_state(Reason::Permission))),
        |_| Ok(true),
        |_| {},
        |snapshot| {
            // The second presentation is the offer's own, after its final
            // check: a newer status commits now if anything lets it.
            if calls.fetch_add(1, Ordering::SeqCst) == 1 {
                let (gateway, session, execution, done, (clock, ids)) = (
                    gateway.gateway(),
                    session.clone(),
                    execution.clone(),
                    Arc::clone(&committed),
                    authorities.clone(),
                );
                let newer = std::thread::spawn(move || {
                    let recorded = gateway.exclusive_blocking(move |inbox| {
                        service_state::record(
                            inbox.store_mut(),
                            &DeterministicAuthorities::new(&*clock, &*ids),
                            &session,
                            &execution,
                            wait_state(Reason::Question),
                            Change::Update,
                        )
                    });
                    done.store(true, Ordering::SeqCst);
                    recorded
                });
                std::thread::sleep(Duration::from_millis(300));
                stale.store(committed.load(Ordering::SeqCst), Ordering::SeqCst);
                if let Ok(mut slot) = racer.lock() {
                    *slot = Some(newer);
                }
            }
            active
                .status_presentation(&session, snapshot)
                .map_err(crate::dogfood::session_status::StatusError::Confirmation)
        },
    )?;
    let newer = racer
        .lock()
        .map_err(|_| "racer slot poisoned")?
        .take()
        .ok_or("the offer never presented")?;
    newer
        .join()
        .map_err(|_| "the newer status producer panicked")???;
    drop(owner);
    assert!(
        !stale.load(Ordering::SeqCst),
        "a newer status committed between the final check and the offer"
    );
    Ok(())
}

#[test]
fn publishing_current_status_retains_a_missing_owner_cause() -> Result {
    use crate::dogfood::session_status::ConfirmationError;
    use std::error::Error;

    let Fixture {
        session,
        emitter,
        active,
        gateway,
        authorities: (clock, ids),
        ..
    } = fixture()?;
    let execution = ExecutionId::new("exe_missing_owner").ok_or("execution")?;
    let owned = session.clone();
    gateway.on_writer(move |inbox| {
        let authorities = DeterministicAuthorities::new(&*clock, &*ids);
        service_state::record(
            inbox.store_mut(),
            &authorities,
            &owned,
            &execution,
            wait_state(Reason::Permission),
            Change::Start,
        )
    })??;

    let error = emitter
        .publish_current(&session, |snapshot| {
            active.status_presentation(&session, snapshot)
        })
        .err()
        .ok_or("published active status without a live owner")?;
    assert_eq!(error.to_string(), "session status owner is unconfirmed");
    assert!(matches!(
        error
            .source()
            .and_then(|cause| cause.downcast_ref::<ConfirmationError>()),
        Some(ConfirmationError::OwnerGone)
    ));
    Ok(())
}
