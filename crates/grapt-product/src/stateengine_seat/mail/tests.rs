//! The mail loop against a scripted subscription that ends as a dropped host
//! ends one, and a wake that records what it was asked, in one shared log.
use super::*;
use grapt_stateengine_ipc::{Event, EventId};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// One scripted subscription: its frames, then the host goes away.
type Script = std::io::Result<Vec<StreamFrame>>;

/// Subscriptions and wakes in the order they happened: `subscribe:<after>`
/// (`head` for none), at its paused-clock second, and `wake:<notice>`.
type Log = Arc<Mutex<Vec<String>>>;

/// Subscriptions in order; once they run out, a quiet subscription.
struct Scripted {
    scripts: VecDeque<Script>,
    log: Log,
    start: tokio::time::Instant,
}

impl Scripted {
    fn new(log: &Log, scripts: impl IntoIterator<Item = Script>) -> Self {
        Self {
            scripts: scripts.into_iter().collect(),
            log: Arc::clone(log),
            start: tokio::time::Instant::now(),
        }
    }
}

struct Frames(VecDeque<StreamFrame>);

impl Source for Scripted {
    type Feed = Frames;

    async fn subscribe(
        &mut self,
        _agent: &AgentId,
        after: Option<EventCursor>,
    ) -> std::io::Result<Frames> {
        let after = after.map_or("head".to_owned(), |cursor| cursor.as_str().to_owned());
        let second = self.start.elapsed().as_secs();
        self.log
            .lock()
            .map_err(|_| std::io::Error::other("poisoned"))?
            .push(format!("subscribe:{after}@{second}"));
        match self.scripts.pop_front() {
            Some(script) => script.map(|frames| Frames(frames.into())),
            None => std::future::pending().await,
        }
    }
}

impl Feed for Frames {
    type Error = std::io::Error;

    async fn next(&mut self) -> std::io::Result<StreamFrame> {
        self.0
            .pop_front()
            .ok_or_else(|| std::io::Error::other("the StateEngine host closed the stream"))
    }
}

/// Records every notice it wakes for, refusing the calls numbered in
/// `refuse` (every call when it holds 0), and owing each of `redrives` once
/// it has been asked for that many wakes.
struct Recorded {
    log: Log,
    refuse: Vec<usize>,
    calls: Mutex<usize>,
    redrives: Mutex<VecDeque<(usize, Redrive<std::io::Error>)>>,
    called: tokio::sync::Notify,
}

impl Recorded {
    fn new(log: &Log, refuse: &[usize]) -> Self {
        Self {
            log: Arc::clone(log),
            refuse: refuse.to_vec(),
            calls: Mutex::new(0),
            redrives: Mutex::default(),
            called: tokio::sync::Notify::new(),
        }
    }
}

impl Wake for Recorded {
    type Error = std::io::Error;

    async fn wake(&self, _agent: &AgentId, notice: &Notice) -> std::io::Result<()> {
        let call = {
            let mut calls = self
                .calls
                .lock()
                .map_err(|_| std::io::Error::other("poisoned"))?;
            *calls += 1;
            *calls
        };
        self.called.notify_waiters();
        let notice = &notice.id;
        if self.refuse.contains(&call) || self.refuse.contains(&0) {
            return Err(std::io::Error::other("the writer is unavailable"));
        }
        self.log
            .lock()
            .map_err(|_| std::io::Error::other("poisoned"))?
            .push(format!("wake:{notice}"));
        Ok(())
    }

    async fn redrive(&self) -> Redrive<std::io::Error> {
        loop {
            let called = self.called.notified();
            let calls = self.calls.lock().map_or(0, |calls| *calls);
            if let Ok(mut owed) = self.redrives.lock() {
                if owed.front().is_some_and(|(after, _)| *after <= calls) {
                    if let Some((_, redrive)) = owed.pop_front() {
                        return redrive;
                    }
                }
            }
            called.await;
        }
    }
}

fn cursor(text: &str) -> Result<EventCursor, Box<dyn std::error::Error>> {
    Ok(EventCursor::parse(&format!("evcur_v1_{text}")).ok_or("cursor")?)
}

/// A mail notice is mail the owner sent the seat.
fn event(kind: EventKind, id: &str, at: &str) -> Result<StreamFrame, Box<dyn std::error::Error>> {
    let payload = match kind {
        EventKind::MailNotice => serde_json::json!({
            "action": "sent",
            "from": {"kind": "owner", "id": "hu_fixture"},
            "to": {"kind": "agent", "id": "ag_fixture"},
            "quiet": false,
        }),
        _ => serde_json::json!({}),
    };
    notice(kind, id, at, payload)
}

fn notice(
    kind: EventKind,
    id: &str,
    at: &str,
    payload: serde_json::Value,
) -> Result<StreamFrame, Box<dyn std::error::Error>> {
    let serde_json::Value::Object(payload) = payload else {
        return Err("payload must be an object".into());
    };
    Ok(StreamFrame::Event(Event {
        cursor: cursor(at)?,
        event_id: EventId(id.to_owned()),
        kind,
        occurred_at_us: 0,
        payload,
    }))
}

fn beat(at: &str) -> Result<StreamFrame, Box<dyn std::error::Error>> {
    Ok(StreamFrame::Heartbeat {
        head_cursor: cursor(at)?,
    })
}

/// Run the loop until it settles into waiting, then return the log.
async fn settle(
    log: &Log,
    scripts: impl IntoIterator<Item = Script>,
    refuse: &[usize],
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    settle_with(log, scripts, Recorded::new(log, refuse)).await
}

async fn settle_with(
    log: &Log,
    scripts: impl IntoIterator<Item = Script>,
    wake: Recorded,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let mut source = Scripted::new(log, scripts);
    let agent = AgentId("ag_fixture".to_owned());
    let ran = tokio::time::timeout(Duration::from_secs(600), run(&mut source, &wake, &agent));
    if ran.await.is_ok() {
        return Err("the mail loop returned".into());
    }
    Ok(log.lock().map_err(|_| "poisoned")?.clone())
}

#[tokio::test(start_paused = true)]
async fn each_notice_wakes_once_and_a_dropped_host_resumes_after_the_last() -> TestResult {
    let log = Log::default();
    let first = vec![
        event(EventKind::MailNotice, "ev_one", "a")?,
        event(EventKind::AgentState, "ev_state", "b")?,
        StreamFrame::Heartbeat {
            head_cursor: cursor("c")?,
        },
        event(EventKind::MailNotice, "ev_two", "d")?,
    ];
    // The host restarts and replays nothing already handled.
    let restarted = vec![event(EventKind::MailNotice, "ev_three", "e")?];
    let gone = Err(std::io::Error::other("the StateEngine endpoint is gone"));
    let log = settle(&log, [Ok(first), gone, Ok(restarted)], &[]).await?;
    assert_eq!(
        log,
        [
            "subscribe:head@0",
            "wake:ev_one",
            "wake:ev_two",
            "subscribe:evcur_v1_d@1",
            "subscribe:evcur_v1_d@3",
            "wake:ev_three",
            "subscribe:evcur_v1_e@4",
        ]
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn only_well_formed_mail_from_others_wakes() -> TestResult {
    let sent = |from: serde_json::Value, quiet: serde_json::Value| serde_json::json!({"action": "sent", "from": from, "quiet": quiet});
    let owner = serde_json::json!({"kind": "owner", "id": "hu_fixture"});
    let payloads = [
        sent(
            serde_json::json!({"kind": "agent", "id": "ag_fixture"}),
            false.into(),
        ),
        serde_json::json!({"action": "read", "recipient": owner}),
        sent(owner.clone(), true.into()),
        sent(serde_json::json!({"kind": "owner"}), false.into()),
        sent(
            serde_json::json!({"kind": "stranger", "id": "x"}),
            false.into(),
        ),
        sent(owner.clone(), "no".into()),
        serde_json::json!({"action": "work_sent", "from": {"kind": "guest"}, "quiet": false}),
    ];
    let mut first = vec![beat("0")?];
    for (at, payload) in payloads.into_iter().enumerate() {
        first.push(notice(
            EventKind::MailNotice,
            &format!("ev_{at}"),
            &at.to_string(),
            payload,
        )?);
    }
    let gone = Err(std::io::Error::other("the StateEngine endpoint is gone"));
    let log = settle(&Log::default(), [Ok(first), gone], &[]).await?;
    assert_eq!(
        log,
        [
            "subscribe:head@0",
            "wake:startup:evcur_v1_0",
            "wake:ev_6",
            "subscribe:evcur_v1_6@1",
            "subscribe:evcur_v1_6@3",
        ]
    );
    Ok(())
}

/// Fresh mail replaces a refused, unlogged startup wake: one wake pays both.
#[tokio::test(start_paused = true)]
async fn fresh_mail_pays_older_debt_in_one_wake() -> TestResult {
    let scripts = [
        Ok(vec![beat("a")?]),
        Ok(vec![event(EventKind::MailNotice, "ev_one", "b")?]),
    ];
    let log = settle(&Log::default(), scripts, &[1]).await?;
    assert_eq!(
        log,
        [
            "subscribe:head@0",
            "subscribe:evcur_v1_a@1",
            "wake:ev_one",
            "subscribe:evcur_v1_b@2",
        ]
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_first_notice_whose_wake_fails_is_owed_without_a_cursor_to_replay_it() -> TestResult {
    let log = Log::default();
    // The host replays nothing: the notice is not in a fresh subscription.
    let first = vec![event(EventKind::MailNotice, "ev_one", "a")?];
    let log = settle(&log, [Ok(first), Ok(vec![beat("a")?])], &[1]).await?;
    assert_eq!(
        &log[..3],
        ["subscribe:head@0", "subscribe:evcur_v1_a@1", "wake:ev_one"]
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn lost_events_are_woken_for_once_a_reopened_stream_has_opened() -> TestResult {
    let log = Log::default();
    let first = vec![
        event(EventKind::MailNotice, "ev_one", "a")?,
        StreamFrame::Lagged {
            missed_through_cursor: cursor("z")?,
        },
    ];
    // The first reopened stream closes before it opens at a head.
    let log = settle(&log, [Ok(first), Ok(Vec::new()), Ok(vec![beat("h")?])], &[]).await?;
    assert_eq!(
        &log[..5],
        [
            "subscribe:head@0",
            "wake:ev_one",
            "subscribe:head@1",
            "subscribe:head@3",
            "wake:lagged:evcur_v1_z",
        ]
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_subscription_that_delivers_resets_the_wait() -> TestResult {
    let log = Log::default();
    let down = || Err(std::io::Error::other("the StateEngine endpoint is gone"));
    let log = settle(
        &log,
        [down(), down(), down(), Ok(vec![beat("a")?]), down()],
        &[],
    )
    .await?;
    // Waits of 1, 2 and 4 seconds, then 1 again once a frame came.
    assert_eq!(
        &log[..7],
        [
            "subscribe:head@0",
            "subscribe:head@1",
            "subscribe:head@3",
            "subscribe:head@7",
            "wake:startup:evcur_v1_a",
            "subscribe:evcur_v1_a@8",
            "subscribe:evcur_v1_a@10",
        ]
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_newer_refused_notice_is_owed_in_place_of_an_older_one() -> TestResult {
    let log = Log::default();
    let first = vec![event(EventKind::MailNotice, "ev_one", "a")?];
    let second = vec![event(EventKind::MailNotice, "ev_two", "b")?];
    let scripts = [Ok(first), Ok(second), Ok(vec![beat("c")?])];
    let log = settle(&log, scripts, &[1, 2]).await?;
    assert_eq!(
        &log[..4],
        [
            "subscribe:head@0",
            "subscribe:evcur_v1_a@1",
            "subscribe:evcur_v1_b@3",
            "wake:ev_two",
        ]
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_lasting_refusal_backs_off_though_frames_arrive() -> TestResult {
    let log = Log::default();
    let notice = || -> Result<Script, Box<dyn std::error::Error>> {
        Ok(Ok(vec![event(EventKind::MailNotice, "ev_one", "a")?]))
    };
    let scripts = [notice()?, notice()?, notice()?, notice()?];
    let log = settle(&log, scripts, &[0]).await?;
    assert_eq!(
        &log[..4],
        [
            "subscribe:head@0",
            "subscribe:evcur_v1_a@1",
            "subscribe:evcur_v1_a@3",
            "subscribe:evcur_v1_a@7",
        ]
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_wake_refused_after_it_was_scheduled_is_woken_again() -> TestResult {
    let log = Log::default();
    let wake = Recorded::new(&log, &[]);
    // Numbered after the startup notice, as any wake's notice is.
    let refused = Redrive {
        notice: Notice {
            seq: 2,
            id: "ev_late".to_owned(),
        },
        refused: Some(std::io::Error::other("the turn could not start")),
    };
    wake.redrives
        .lock()
        .map_err(|_| "poisoned")?
        .push_back((0, refused));
    let log = settle_with(&log, [Ok(Vec::new()), Ok(vec![beat("a")?])], wake).await?;
    assert_eq!(
        &log[..3],
        ["subscribe:head@0", "subscribe:head@1", "wake:ev_late"]
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn an_older_redrive_never_replaces_newer_debt() -> TestResult {
    let log = Log::default();
    let wake = Recorded::new(&log, &[2]);
    // After the second notice is refused, the first one's wake is refused too.
    let older = Redrive {
        notice: Notice {
            seq: 1,
            id: "ev_one".to_owned(),
        },
        refused: Some(std::io::Error::other("the turn could not start")),
    };
    wake.redrives
        .lock()
        .map_err(|_| "poisoned")?
        .push_back((2, older));
    let first = vec![
        event(EventKind::MailNotice, "ev_one", "a")?,
        event(EventKind::MailNotice, "ev_two", "b")?,
    ];
    let scripts = [Ok(first), Ok(Vec::new()), Ok(vec![beat("c")?])];
    let log = settle_with(&log, scripts, wake).await?;
    assert_eq!(
        &log[..5],
        [
            "subscribe:head@0",
            "wake:ev_one",
            "subscribe:evcur_v1_b@1",
            "subscribe:evcur_v1_b@3",
            "wake:ev_two",
        ]
    );
    Ok(())
}
