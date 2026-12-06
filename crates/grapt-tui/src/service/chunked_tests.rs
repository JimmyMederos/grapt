//! The service seam over a real hyper service on loopback. hyper frames
//! every reply without a declared length in `Transfer-Encoding: chunked`,
//! so each body here arrives cut into chunks wherever the test splits it:
//! inside a multibyte character, inside the JSON, one byte at a time.
use super::Events;
use crate::test_support::hyper_peer::{Feed, HyperPeer, Reply};
use crate::test_support::Result;
use grapt_client::{
    BasicCredential, Bounds, Connection, FramePoll, HttpConnection, Operation, Transport,
    WireRequest,
};
use std::sync::{mpsc, Arc, Mutex};

const JSON: &str = "[{\"id\":\"prj_1\",\"name\":\"caf\u{e9} \u{2014} \u{4e16}\u{754c} \u{2713}\"}]";
const EVENT_DATA: &str = "{\"type\":\"server.heartbeat\",\"text\":\"h\u{e9}llo \u{4e16}\u{754c}\"}";

fn attach(peer: &HyperPeer) -> Result<HttpConnection> {
    Ok(HttpConnection::attach(
        peer.address,
        BasicCredential::new("fixture", "not-a-real-secret")?,
        Bounds::PRODUCTION,
    ))
}

/// A service whose event subscriptions are handed to the test to feed, and
/// whose every other reply is [`JSON`] cut into `size`-byte chunks.
fn service(size: usize) -> Result<(HyperPeer, mpsc::Receiver<Feed>)> {
    let (feeds, opened) = mpsc::channel();
    let feeds = Arc::new(Mutex::new(feeds));
    let peer = HyperPeer::start(move |seen| {
        if seen.path == "/api/event" {
            let (feed, reply) = Feed::open();
            if let Ok(feeds) = feeds.lock() {
                let _ = feeds.send(feed);
            }
            reply
        } else {
            Reply::split(JSON.as_bytes(), size)
        }
    })?;
    Ok((peer, opened))
}

fn event(index: usize) -> String {
    format!("data: {EVENT_DATA}\nid: {index}\n\n")
}

/// Feed three events, each cut into `size`-byte chunks.
fn feed_events(feed: &Feed, size: usize) -> Result {
    for index in 0..3 {
        for piece in event(index).as_bytes().chunks(size) {
            if !feed.send(piece) {
                return Err("the service dropped the event stream".into());
            }
        }
    }
    Ok(())
}

fn expect_events(mut next: impl FnMut() -> Result<FramePoll>) -> Result {
    for index in 0..3 {
        let mut frame = next()?;
        for _ in 0..5_000 {
            if frame != FramePoll::Idle {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
            frame = next()?;
        }
        assert_eq!(
            frame,
            FramePoll::Positioned {
                id: index.to_string(),
                data: EVENT_DATA.to_owned(),
            }
        );
    }
    Ok(())
}

/// Run `test` on its own thread and fail it after ten seconds: a read that
/// misframes a body may block, and must fail the test rather than hang it.
fn within(test: fn() -> Result) -> Result {
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(test().map_err(|error| error.to_string()));
    });
    Ok(finished.recv_timeout(std::time::Duration::from_secs(10))??)
}

#[test]
fn a_chunked_reply_reaches_every_read_path_as_its_body_alone() -> Result {
    within(chunked_replies)
}

#[test]
fn a_chunked_event_stream_split_anywhere_yields_its_events_intact() -> Result {
    within(chunked_events)
}

fn chunked_replies() -> Result {
    for size in [1, 3, 7, 4096] {
        let (peer, _feeds) = service(size)?;
        let mut connection = attach(&peer)?;
        let request = WireRequest::new(Operation::ProjectList, None, None)?;

        let blocking = connection.call(&request)?;
        assert_eq!(
            (blocking.status, blocking.body.as_slice()),
            (200, JSON.as_bytes())
        );

        assert!(connection.begin_read(&request)?.is_none());
        let mut incremental = connection.poll_read()?;
        for _ in 0..5_000 {
            if incremental.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
            incremental = connection.poll_read()?;
        }
        let incremental = incremental.ok_or("the incremental read never completed")?;
        assert_eq!(
            incremental.body.as_slice(),
            JSON.as_bytes(),
            "{size}-byte chunks"
        );
    }
    Ok(())
}

fn chunked_events() -> Result {
    for size in [1, 2, 5, 13] {
        let (peer, feeds) = service(4096)?;
        let mut connection = attach(&peer)?;

        // The subscription the TUI's event reader opens and blocks on. Each
        // stream ends cleanly after its events, so framing that is misread
        // shows as a wrong or missing event, never as a test that hangs.
        Events::subscribe(&mut connection);
        let feed = feeds.recv_timeout(std::time::Duration::from_secs(5))?;
        assert!(Events::subscribed(&connection), "{size}-byte chunks");
        feed_events(&feed, size)?;
        drop(feed);
        expect_events(|| Ok(Events::wait_frame(&mut connection)?))?;
        expect_closed(&mut connection)?;

        // The incremental reconnect, which hands its socket on mid-chunk.
        let mut opened = connection.begin_reconnect()?;
        for _ in 0..5_000 {
            if opened.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
            opened = connection.poll_reconnect()?;
        }
        assert_eq!(opened, Some(true), "the reconnect never installed");
        let feed = feeds.recv_timeout(std::time::Duration::from_secs(5))?;
        feed_events(&feed, size)?;
        drop(feed);
        expect_events(|| Ok(connection.poll_frame()?))?;
        expect_closed(&mut connection)?;
    }
    Ok(())
}

fn expect_closed(connection: &mut HttpConnection) -> Result {
    for _ in 0..5_000 {
        match connection.poll_frame()? {
            FramePoll::Closed => return Ok(()),
            FramePoll::Idle => std::thread::sleep(std::time::Duration::from_millis(1)),
            other => return Err(format!("expected the stream to end, got {other:?}").into()),
        }
    }
    Err("the stream never ended".into())
}
