//! The capture stream's product-level journeys (charter
//! EVENT-STREAM-REPLAY-CURSOR-01, revision 8, obligation B4).
//!
//! Everything goes through the shipped binary against a disposable
//! installation and a scripted loopback provider. The replay-and-restart
//! journey asserts that a stream opened mid-turn presents every durable
//! session row exactly once with the same reconstruction the live sink
//! uses on a continuing stream, and that a
//! restarted product replays the identical coordinate sequence before it
//! appends new rows. The live-cross journey asserts that the mid-turn
//! stream crosses from replay into live at the provider hold, and that a
//! second stream resumed from an explicit live checkpoint completes
//! the durable ground truth with no duplicates and no gaps.
#![cfg(feature = "loopback-provider-testkit")]

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use grapt_store::{apply_migrations, EventStore, MigrationOutcome, ProductionMigrations};

#[path = "support/poll_deadline.rs"]
mod poll_deadline;
use poll_deadline::PollDeadline;

#[path = "support/barrier.rs"]
mod barrier;
use barrier::Barrier;

#[allow(dead_code)]
#[path = "support/http_request.rs"]
mod http_request;
use http_request::{answer, json_with_read_timeout, percent_encode, request};

const AUTHORIZATION: &str = "Basic YWxwaGE6emVwaHly";
// The product's bounded continuation can legitimately exceed 64 KiB before
// its 4 MiB context wall. Keep the loopback transport bounded while allowing
// structural-bound journeys to reach the product admission owner.
const PROVIDER_HEADER_BYTES: usize = 64 * 1_024;
// A legal 1 MiB tool artifact plus JSON framing must reach the scripted provider.
const PROVIDER_BODY_BYTES: usize = 2 * 1_024 * 1_024;
const PROVIDER_REQUEST_BYTES: usize = 2 * 1_024 * 1_024;
const BARRIER_ALLOWANCE: Duration = Duration::from_secs(30);

// The fixture modules are shared with the dogfood_headless root, which uses
// every item; this journey uses a subset, so the remainder stays admitted.
#[allow(dead_code)]
#[path = "support/shipped_cli.rs"]
mod shipped_cli;

#[path = "support/catalog_boundary.rs"]
mod catalog_boundary;

#[allow(dead_code)]
#[path = "dogfood_headless/terminal_coordination.rs"]
mod terminal_coordination;

#[path = "dogfood_headless/client_allowance.rs"]
mod client_allowance;

#[allow(dead_code)]
#[path = "dogfood_headless/provider_fixture.rs"]
mod provider_fixture;
use provider_fixture::*;

#[allow(dead_code)]
#[path = "dogfood_headless/provider_profile.rs"]
mod provider_profile;
use provider_profile::*;

#[allow(dead_code)]
#[path = "dogfood_headless/process_fixture.rs"]
mod process_fixture;
use process_fixture::{await_ready, spawn};

#[cfg(target_os = "linux")]
#[path = "capture/cmdline_stress.rs"]
mod cmdline_stress;

fn json(address: SocketAddr, method: &str, path: &str, body: &str) -> serde_json::Value {
    json_with_read_timeout(address, method, path, body, Duration::from_secs(8))
}

/// Create a session pinned to one location and return its id plus the
/// directory the product resolved for it, exactly as the session reads it
/// back. The capture query must carry that read-back value verbatim: the
/// location filter matches the directory the session-list projection stored.
fn create_at(address: SocketAddr, directory: &Path) -> (String, String) {
    let body = serde_json::json!({
        "location": { "directory": directory.to_string_lossy().into_owned() }
    })
    .to_string();
    let created = json(address, "POST", "/api/session", &body);
    let id = created["data"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("created session had no id: {created}"))
        .to_owned();
    let directory = created["data"]["location"]["directory"]
        .as_str()
        .unwrap_or_else(|| panic!("created session had no resolved location: {created}"))
        .to_owned();
    (id, directory)
}

/// Open the capture stream and return the connection once the connected
/// frame has arrived. An empty query is the all-aggregate interest.
fn capture_stream(address: SocketAddr, query: &str) -> (TcpStream, Vec<u8>) {
    let path = if query.is_empty() {
        "/api/capture/v1/events".to_owned()
    } else {
        format!("/api/capture/v1/events?{query}")
    };
    let mut stream = TcpStream::connect(address)
        .unwrap_or_else(|error| panic!("capture stream connect failed: {error}"));
    stream
        .set_read_timeout(Some(Duration::from_secs(8)))
        .unwrap_or_else(|error| panic!("capture read timeout failed: {error}"));
    stream
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: {address}\r\nAuthorization: {AUTHORIZATION}\r\nConnection: close\r\n\r\n").as_bytes())
        .unwrap_or_else(|error| panic!("capture request failed: {error}"));
    let mut observed = Vec::new();
    let mut chunk = [0u8; 8_192];
    for _ in 0..64 {
        let count = stream
            .read(&mut chunk)
            .unwrap_or_else(|error| panic!("capture connect read failed: {error}"));
        observed.extend_from_slice(&chunk[..count]);
        if String::from_utf8_lossy(&observed).contains("capture.connected") {
            return (stream, observed);
        }
    }
    panic!(
        "capture stream carried no connected frame: {}",
        String::from_utf8_lossy(&observed)
    );
}

const EXECUTION_SUCCEEDED: &str = "session.execution.succeeded";

fn collect(mut stream: TcpStream, mut observed: Vec<u8>, terminal: &str, count: usize) -> String {
    read_until(&mut stream, &mut observed, terminal, count);
    String::from_utf8_lossy(&observed).into_owned()
}

fn read_until(stream: &mut TcpStream, observed: &mut Vec<u8>, terminal: &str, count: usize) {
    let marker = format!(r#""type":"{terminal}""#);
    let mut chunk = [0u8; 8_192];
    let mut complete_frames = 0;
    for _ in 0..4096 {
        assert!(
            observed.len() <= 4 * 1024 * 1024,
            "capture witness exceeded its byte bound"
        );
        // A frame can cross TCP segments. Count only type markers before
        // the last SSE frame terminator, so a partial frame cannot finish a wait.
        if let Some((complete, _)) = String::from_utf8_lossy(observed).rsplit_once("\n\n") {
            complete_frames = complete.matches(&marker).count();
            if complete_frames >= count {
                return;
            }
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => observed.extend_from_slice(&chunk[..count]),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break
            }
            Err(error) => panic!("capture read failed: {error}"),
        }
    }
    panic!(
        "capture stream carried {complete_frames} of {count} expected {terminal} frames: {}",
        String::from_utf8_lossy(&observed[observed.len().saturating_sub(4096)..])
    );
}

fn data_frames(observed: &str) -> Vec<serde_json::Value> {
    observed
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|encoded| serde_json::from_str(encoded).ok())
        .collect()
}

fn first_frame(observed: &str) -> serde_json::Value {
    data_frames(observed)
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("stream carried no frame"))
}

fn assert_continuing(observed: &str) {
    assert!(
        data_frames(observed)
            .iter()
            .all(|frame| frame["type"] != "capture.terminated"),
        "normal completion terminated capture: {observed}"
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameKind {
    Event,
    Skipped,
}

/// One presented capture row: the durable coordinate and what the wire said.
#[derive(Debug)]
struct CapturedRow {
    aggregate: String,
    seq: u64,
    frame: FrameKind,
    /// The stored kind (Skipped) or the wire event type (Event).
    kind: String,
}

fn capture_rows(observed: &str) -> Vec<CapturedRow> {
    let mut rows = Vec::new();
    for value in data_frames(observed) {
        let frame = match value.get("type").and_then(serde_json::Value::as_str) {
            Some("capture.event") => FrameKind::Event,
            Some("capture.skipped") => FrameKind::Skipped,
            _ => continue,
        };
        let kind = match frame {
            FrameKind::Event => value["event"]["type"]
                .as_str()
                .unwrap_or_else(|| panic!("event frame carried no wire type: {value}"))
                .to_owned(),
            FrameKind::Skipped => value["kind"]
                .as_str()
                .unwrap_or_else(|| panic!("skipped frame carried no kind: {value}"))
                .to_owned(),
        };
        let coordinate = &value["coordinate"];
        let aggregate = coordinate["aggregateID"]
            .as_str()
            .unwrap_or_else(|| panic!("row frame carried no aggregate: {value}"))
            .to_owned();
        let seq = coordinate["seq"]
            .as_u64()
            .unwrap_or_else(|| panic!("row frame carried no sequence: {value}"));
        if frame == FrameKind::Event {
            let durable_aggregate = value["event"]["durable"]["aggregateID"]
                .as_str()
                .unwrap_or_else(|| panic!("durable event carried no aggregate: {value}"));
            assert_eq!(
                durable_aggregate, aggregate,
                "durable reference disagrees with its coordinate: {value}"
            );
            if let Some(session) = value["event"]["data"]["sessionID"].as_str() {
                assert_eq!(
                    session, aggregate,
                    "event payload sessionID disagrees with its coordinate: {value}"
                );
            }
        }
        rows.push(CapturedRow {
            aggregate,
            seq,
            frame,
            kind,
        });
    }
    rows
}

fn coordinates(observed: &str) -> Vec<(String, u64, String)> {
    capture_rows(observed)
        .into_iter()
        .map(|row| (row.aggregate, row.seq, row.kind))
        .collect()
}

/// The durable ground truth, read after the product is dead: every session
/// row the engine committed, in the store's own presentation order. This
/// mirrors the capture page's all-interest SQL exactly.
fn durable_rows(database: &Path) -> Vec<(String, u64, String)> {
    let connection = rusqlite::Connection::open(database)
        .unwrap_or_else(|error| panic!("ground truth store open failed: {error}"));
    let mut statement = connection
        .prepare(
            "SELECT aggregate_id, seq, type FROM event \
             WHERE aggregate_family = 'session' ORDER BY aggregate_id, seq",
        )
        .unwrap_or_else(|error| panic!("ground truth query failed: {error}"));
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                u64::try_from(row.get::<_, i64>(1)?).unwrap_or(u64::MAX),
                row.get::<_, String>(2)?,
            ))
        })
        .unwrap_or_else(|error| panic!("ground truth read failed: {error}"))
        .collect::<Result<Vec<_>, _>>()
        .unwrap_or_else(|error| panic!("ground truth row failed: {error}"));
    rows
}

/// The capture law, stated from the wire's perspective: for each stored kind,
/// what the stream must present. "either" names the payload-dependent cases:
/// the projection reconstructs when the stored payload carries everything the
/// wire form needs (replay coordinates, an executor selection), and skips by
/// name when it does not. Every other kind is durable truth the wire cannot
/// reconstruct from the stored row alone, so it is named, skipped, and the
/// cursor still advances over it.
fn expected(kind: &str) -> &'static str {
    match kind {
        "session.input.admitted.1"
        | "session.input.promoted.1"
        | "session.agent.selected.1"
        | "session.model.selected.1"
        | "session.subagent-model.selected.1"
        | "session.subagent-model.cleared.1"
        | "session.execution.started.1"
        | "session.execution.succeeded.1"
        | "session.execution.failed.1"
        | "session.execution.interrupted.1"
        | "session.compaction.ended.1" => "event",
        "permission.asked.2"
        | "permission.replied.2"
        | "session.assistant-message.opened.1"
        | "session.assistant-message.opened.2" => "either",
        _ => "skipped",
    }
}

/// The wire type a stored kind reconstructs to. The durable kind is
/// versioned storage vocabulary; the wire type is usually the kind minus its
/// version, except the assistant opening, which the projection reconstructs
/// as the Step start when the stored payload carries the selection.
fn wire_kind(kind: &str) -> &str {
    if kind == "session.assistant-message.opened.2" {
        return "session.step.started";
    }
    match kind.rfind('.') {
        Some(dot) if dot > 0 => &kind[..dot],
        _ => kind,
    }
}

fn assert_rows_match_truth(rows: &[CapturedRow], truth: &[(String, u64, String)], label: &str) {
    let stored: BTreeMap<_, _> = truth
        .iter()
        .map(|(aggregate, seq, kind)| ((aggregate, *seq), kind.as_str()))
        .collect();
    for row in rows {
        let key = (&row.aggregate, row.seq);
        let kind = *stored
            .get(&key)
            .unwrap_or_else(|| panic!("{label}: coordinate {key:?} is not in the durable truth"));
        match (row.frame, expected(kind)) {
            (FrameKind::Event, "event") | (FrameKind::Event, "either") => assert_eq!(
                row.kind,
                wire_kind(kind),
                "{label}: {key:?}: stored {kind} projected to {}",
                row.kind
            ),
            (FrameKind::Skipped, "skipped") | (FrameKind::Skipped, "either") => assert_eq!(
                row.kind, kind,
                "{label}: {key:?}: stored {kind} was skipped as {}",
                row.kind
            ),
            (FrameKind::Event, want) => {
                panic!("{label}: {key:?}: presented an event where {want} is owed")
            }
            (FrameKind::Skipped, want) => panic!("{label}: {key:?}: skipped where {want} is owed"),
        }
    }
}

/// The full bijection: the stream presented exactly the durable truth, no
/// more, no less. The partial form is for streams that lawfully resume
/// mid-history.
fn assert_capture_matches_truth(stream: &str, truth: &[(String, u64, String)], label: &str) {
    let rows = capture_rows(stream);
    assert_eq!(
        rows.len(),
        truth.len(),
        "{label}: the stream presented {} rows, the store holds {}",
        rows.len(),
        truth.len()
    );
    assert_rows_match_truth(&rows, truth, label);
}

/// The positive witnesses: the journey actually carried the interesting
/// shapes, so the bijection above is not vacuously small.
fn assert_witnesses(stream: &str) {
    let rows = capture_rows(stream);
    let event = |wanted: &str| {
        rows.iter()
            .any(|row| row.frame == FrameKind::Event && row.kind == wanted)
    };
    let skipped = |wanted: &str| {
        rows.iter()
            .any(|row| row.frame == FrameKind::Skipped && row.kind == wanted)
    };
    for (kind, label) in [
        ("session.input.admitted", "admitted input"),
        ("session.execution.started", "execution start"),
        ("session.step.started", "step start"),
        ("session.execution.succeeded", "execution success"),
    ] {
        assert!(event(kind), "journey carried no {label}: {rows:?}");
    }
    assert!(
        skipped("session.created.1"),
        "journey carried no session creation: {rows:?}"
    );
    assert!(
        skipped("session.content.appended.1") || skipped("session.content-block.opened.1"),
        "journey carried no named content skip: {rows:?}"
    );
}

fn held_output() -> (Script, Arc<Barrier>, Arc<Barrier>) {
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let script = Script::HeldOutput {
        bytes: 1_024,
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    };
    (script, entered, release)
}

fn post_prompt(address: SocketAddr, path: &str, prompt: &str, label: &str) {
    let (status, body) = request(address, "POST", path, prompt);
    assert_eq!(status, 200, "{label}: {}", String::from_utf8_lossy(&body));
}

#[test]
fn capture_replay_and_restart_journey() {
    let _journey = process_journey_custody();
    let base = root("capture-replay");
    let _cleanup = terminal_coordination::RootCleanup(base.clone());
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
    let root = layout.service.as_path();
    // Turn one holds its provider response between two latches: the first
    // stream opens on the exact mid-turn page (step rows committed,
    // response held, no reconcile yet), and the execution terminal
    // fires only while the stream is subscribed. Turn two runs normally on a continuing stream.
    let (held, entered, release) = held_output();
    let provider = ProviderFixture::start(vec![held, Script::Success]);
    let mut child = layout.spawn(provider.address);
    let address = await_ready(root, &mut child);

    // The route is authenticated before any other refusal exists.
    let unauthenticated = answer(
        address,
        "GET",
        "/api/capture/v1/events",
        "",
        Duration::from_secs(8),
        None,
    );
    assert_eq!(
        unauthenticated.status,
        401,
        "unauthenticated capture: {}",
        String::from_utf8_lossy(&unauthenticated.body)
    );
    let (status, body) = request(address, "GET", "/api/capture/v1/events?cursor=garbage", "");
    assert_eq!(
        status,
        400,
        "malformed cursor: {}",
        String::from_utf8_lossy(&body)
    );
    assert!(
        String::from_utf8_lossy(&body).contains("invalid capture cursor"),
        "malformed cursor refusal misnamed: {}",
        String::from_utf8_lossy(&body)
    );

    let (session, _) = create_at(address, &layout.workspace);
    let prompt_path = format!("/api/session/{session}/prompt");
    let prompt =
        r#"{"id":"msg_capture_replay_1","text":"hello replay","delivery":"queue","resume":true}"#;
    post_prompt(address, &prompt_path, prompt, "prompt");
    entered.wait();
    // The provider request is read and the response is held: the step rows
    // are committed and the turn owes the rest. The stream opens into that
    // exact state; releasing it settles the turn under the stream.
    let (stream, observed) = capture_stream(address, "");
    release.wait();
    let stream_a = collect(stream, observed, EXECUTION_SUCCEEDED, 1);
    child.stop_after_witness(root);

    let truth_a = durable_rows(&root.join("database.sqlite3"));
    assert!(
        !truth_a.is_empty(),
        "journey committed no durable session rows"
    );
    let first = first_frame(&stream_a);
    assert_eq!(
        first["type"].as_str(),
        Some("capture.connected"),
        "first frame: {first}"
    );
    assert_eq!(first["version"].as_u64(), Some(1), "first frame: {first}");
    assert_eq!(
        first["interest"].as_str(),
        Some("all"),
        "first frame: {first}"
    );
    assert_continuing(&stream_a);
    assert_capture_matches_truth(&stream_a, &truth_a, "stream a");
    assert_witnesses(&stream_a);

    // The restart witness: the same installation relaunches, and a second
    // journey replays the first journey's coordinates identically before it
    // appends the new turn's rows. The second stream opens while the
    // restarted product is idle, so its replay is pure and the boundary
    // that ends it belongs to the second turn alone.
    let mut child = layout.spawn(provider.address);
    let address = await_ready(root, &mut child);
    let (stream, observed) = capture_stream(address, "");
    let prompt =
        r#"{"id":"msg_capture_replay_2","text":"hello restart","delivery":"queue","resume":true}"#;
    post_prompt(address, &prompt_path, prompt, "restart prompt");
    let stream_b = collect(stream, observed, EXECUTION_SUCCEEDED, 2);
    child.stop_after_witness(root);

    let truth_b = durable_rows(&root.join("database.sqlite3"));
    assert!(
        truth_b.len() > truth_a.len(),
        "restart journey committed no new rows: {} then {}",
        truth_a.len(),
        truth_b.len()
    );
    assert_continuing(&stream_b);
    assert_capture_matches_truth(&stream_b, &truth_b, "stream b");
    let replayed = coordinates(&stream_a);
    let resumed = coordinates(&stream_b);
    assert!(
        resumed.starts_with(&replayed),
        "restart replay diverged from the original journey"
    );
}

#[test]
fn capture_replay_crosses_live_and_resumes_exactly_once() {
    const CHECKPOINT_TURNS: usize = 6;
    let _journey = process_journey_custody();
    let base = root("capture-cross");
    let _cleanup = terminal_coordination::RootCleanup(base.clone());
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
    let root = layout.service.as_path();
    // Turn one holds its provider response between the two latches, so the
    // first stream opens mid-turn on a deterministic page: everything the
    // step committed is replay, everything the turn still owes is live.
    // The final turn runs normally on the resumed stream.
    let (held, entered, release) = held_output();
    let mut scripts = vec![held];
    scripts.extend((0..CHECKPOINT_TURNS).map(|_| Script::Success));
    let provider = ProviderFixture::start(scripts);
    let mut child = layout.spawn(provider.address);
    let address = await_ready(root, &mut child);
    let (session, _) = create_at(address, &layout.workspace);
    let prompt_path = format!("/api/session/{session}/prompt");

    let prompt =
        r#"{"id":"msg_capture_cross_1","text":"first turn","delivery":"queue","resume":true}"#;
    post_prompt(address, &prompt_path, prompt, "prompt one");
    entered.wait();
    let (mut stream, mut observed) = capture_stream(address, "");
    release.wait();
    // Small ordinary turns reach the periodic live checkpoint. Wait for each
    // execution's success before submitting another input. A wake admitted
    // but not yet executing is absent from /api/session/active, and several
    // queued inputs can run within one execution.
    read_until(&mut stream, &mut observed, EXECUTION_SUCCEEDED, 1);
    for ordinal in 1..CHECKPOINT_TURNS {
        let body = serde_json::json!({"id":format!("msg_capture_checkpoint_{ordinal}"),
            "text":"checkpoint turn","delivery":"queue","resume":true});
        json(address, "POST", &prompt_path, &body.to_string());
        read_until(&mut stream, &mut observed, EXECUTION_SUCCEEDED, ordinal + 1);
    }
    let stream_1 = collect(stream, observed, "capture.cursor", 1);
    // A read can carry frames past the checkpoint. Resume from exactly the
    // prefix the token covers, rather than claiming its tail was checkpointed.
    let marker = stream_1
        .find("\"type\":\"capture.cursor\"")
        .unwrap_or_else(|| panic!("capture carried no checkpoint"));
    let end = marker
        + stream_1[marker..]
            .find("\n\n")
            .unwrap_or_else(|| panic!("checkpoint frame incomplete"))
        + 2;
    let stream_1 = &stream_1[..end];
    assert_continuing(stream_1);
    let checkpoint = data_frames(stream_1)
        .into_iter()
        .find(|frame| frame["type"] == "capture.cursor")
        .unwrap_or_else(|| panic!("capture checkpoint missing"));
    let cursor_1 = checkpoint["cursor"]
        .as_str()
        .unwrap_or_else(|| panic!("checkpoint carried no cursor"));
    let rows_1 = capture_rows(stream_1);
    assert!(
        rows_1.iter().any(|row| row.frame == FrameKind::Event),
        "stream one carried no projected rows: {rows_1:?}"
    );

    // Resume from the live checkpoint. Rows after it are still owed on
    // resume alongside the final execution's new rows.
    let (stream, observed) =
        capture_stream(address, &format!("cursor={}", percent_encode(cursor_1)));
    let prompt =
        r#"{"id":"msg_capture_cross_2","text":"second turn","delivery":"queue","resume":true}"#;
    json(address, "POST", &prompt_path, prompt);
    let completed = rows_1
        .iter()
        .filter(|row| row.kind == EXECUTION_SUCCEEDED)
        .count();
    assert!(
        completed <= CHECKPOINT_TURNS,
        "unexpected execution before resume"
    );
    let stream_2 = collect(
        stream,
        observed,
        EXECUTION_SUCCEEDED,
        CHECKPOINT_TURNS + 1 - completed,
    );
    assert_continuing(&stream_2);
    let rows_2 = capture_rows(&stream_2);
    assert!(!rows_2.is_empty(), "the resumed stream carried no rows");

    child.stop_after_witness(root);
    let truth = durable_rows(&root.join("database.sqlite3"));

    assert_checkpoint_stream_union(&rows_1, &rows_2, &truth);
}

fn assert_checkpoint_stream_union(
    rows_1: &[CapturedRow],
    rows_2: &[CapturedRow],
    truth: &[(String, u64, String)],
) {
    let held_1: HashSet<(String, u64)> = rows_1
        .iter()
        .map(|row| (row.aggregate.clone(), row.seq))
        .collect();
    let held_2: HashSet<(String, u64)> = rows_2
        .iter()
        .map(|row| (row.aggregate.clone(), row.seq))
        .collect();
    let repeated = held_1.intersection(&held_2).next();
    assert_eq!(
        repeated, None,
        "the resumed stream re-presented a row the first stream already carried"
    );
    let union: HashSet<_> = held_1.union(&held_2).cloned().collect();
    let store: HashSet<(String, u64)> = truth
        .iter()
        .map(|(aggregate, seq, _)| (aggregate.clone(), *seq))
        .collect();
    assert_eq!(
        union,
        store,
        "the two streams' union differs from the durable ground truth: \
         union={} store={}",
        union.len(),
        store.len()
    );
    assert_rows_match_truth(rows_1, truth, "stream one rows");
    assert_rows_match_truth(rows_2, truth, "stream two rows");
}

#[test]
fn capture_location_interest_presents_only_its_own_location() {
    let _journey = process_journey_custody();
    let root = root("capture-location");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 120_000);
    // Two sibling locations inside the fixture's own Git boundary. Both
    // directories must exist before their sessions can be created, and the
    // location filter below matches the session-list projection's stored
    // directory, not the event stream itself.
    let location_a = root.join("loc-a");
    let location_b = root.join("loc-b");
    fs::create_dir_all(&location_a)
        .unwrap_or_else(|error| panic!("location a creation failed: {error}"));
    fs::create_dir_all(&location_b)
        .unwrap_or_else(|error| panic!("location b creation failed: {error}"));
    // Session B holds its provider response between the two latches, so its
    // early step rows commit while the location stream is live. Session A
    // runs normally, and its terminal settles the stream.
    let (held, entered, release) = held_output();
    let provider = ProviderFixture::start(vec![held, Script::Success]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);

    let (session_a, directory_a) = create_at(address, &location_a);
    let (session_b, _) = create_at(address, &location_b);

    // The stream opens into the location page and joins live: A's creation
    // row is replay, everything the turns still owe arrives under the join.
    let (stream, observed) = capture_stream(
        address,
        &format!("location[directory]={}", percent_encode(&directory_a)),
    );

    let prompt =
        r#"{"id":"msg_capture_loc_b","text":"held turn","delivery":"queue","resume":true}"#;
    post_prompt(
        address,
        &format!("/api/session/{session_b}/prompt"),
        prompt,
        "prompt b",
    );
    entered.wait();
    // B's step rows are now durable while the stream is subscribed: the
    // live-join window in which the location filter must keep them out.
    let prompt =
        r#"{"id":"msg_capture_loc_a","text":"closing turn","delivery":"queue","resume":true}"#;
    post_prompt(
        address,
        &format!("/api/session/{session_a}/prompt"),
        prompt,
        "prompt a",
    );
    let stream_a = collect(stream, observed, EXECUTION_SUCCEEDED, 1);
    release.wait();
    // A's terminal reached the continuing stream; B now completes and its remaining
    // rows commit, so the ground truth below spans both locations.
    child.stop_after_witness(&root);

    let truth = durable_rows(&root.join("database.sqlite3"));
    let truth_a: Vec<(String, u64, String)> = truth
        .iter()
        .filter(|(aggregate, _, _)| *aggregate == session_a)
        .cloned()
        .collect();
    let truth_b: usize = truth
        .iter()
        .filter(|(aggregate, _, _)| *aggregate == session_b)
        .count();
    assert!(
        !truth_a.is_empty(),
        "the journey committed no durable rows for its own location"
    );
    assert!(
        truth_b >= 6,
        "the held session committed no early rows under the live join: {truth_b}"
    );
    let first = first_frame(&stream_a);
    assert_eq!(
        first["interest"]["directory"].as_str(),
        Some(directory_a.as_str()),
        "interest echo: {first}"
    );
    assert_continuing(&stream_a);
    let rows = capture_rows(&stream_a);
    assert!(!rows.is_empty(), "the location stream carried no rows");
    for row in &rows {
        assert_eq!(
            row.aggregate, session_a,
            "presented a foreign-location row: ({}, {})",
            row.aggregate, row.seq
        );
    }
    assert_capture_matches_truth(&stream_a, &truth_a, "location stream");
    assert_witnesses(&stream_a);
}
