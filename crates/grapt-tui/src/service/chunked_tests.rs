//! The service seam over a real hyper service on loopback, which sends every
//! body in `Transfer-Encoding: chunked`, cut inside multibyte characters,
//! inside the JSON and one byte at a time.
use super::Events;
use crate::test_support::hyper_peer::{Feed, HyperPeer, Reply};
use crate::test_support::{settled, Result};
use grapt_client::{
    BasicCredential, Bounds, CatalogOperation, Connection, FramePoll, HttpConnection, Operation,
    Transport, WireRequest,
};
use std::sync::{mpsc, Mutex};
use std::time::Duration;

// The shared cuts end chunks at body bytes 1, 3, 8 and 21, and restart with
// each event: each payload puts a multibyte character across one of them.
/// `é` spans bytes 2-3 and `界` bytes 7-9, so both are split.
const JSON: &str = "[\"\u{e9}\u{4e16}\u{754c} caf\u{e9} \u{2014} \u{2713}\"]";
/// After `data: `, `é` spans event bytes 7-8, split at 8.
const EVENT_DATA: &str = "\"\u{e9}h\u{e9}llo \u{4e16}\u{754c}\"";

/// A connection to a service whose event subscriptions are handed to the
/// test to feed, and whose every other reply is [`JSON`].
fn service() -> Result<(HyperPeer, mpsc::Receiver<Feed>, HttpConnection)> {
    let (feeds, opened) = mpsc::channel();
    let feeds = Mutex::new(feeds);
    let peer = HyperPeer::start(move |seen| {
        if seen.path != "/api/event" {
            return Reply::Body(200, JSON.as_bytes().to_vec());
        }
        let (feed, reply) = Feed::open(&[]);
        let _ = feeds.lock().map(|feeds| feeds.send(feed));
        reply
    })?;
    let credential = BasicCredential::new("fixture", "not-a-real-secret")?;
    let connection = HttpConnection::attach(peer.address, credential, Bounds::PRODUCTION);
    Ok((peer, opened, connection))
}

/// Feed the next subscription three positioned events, then end it, and
/// expect exactly those events in order and a clean end from `next`.
fn three_events(
    feeds: &mpsc::Receiver<Feed>,
    mut next: impl FnMut() -> Result<FramePoll>,
) -> Result {
    let feed = feeds.recv_timeout(Duration::from_secs(5))?;
    for id in 0..3 {
        assert!(feed.send(format!("data: {EVENT_DATA}\nid: {id}\n\n").as_bytes()));
    }
    drop(feed);
    let mut frames = Vec::new();
    settled(|| match next().map_err(|error| error.to_string()) {
        Ok(FramePoll::Idle) => false,
        frame => {
            let end = !matches!(frame, Ok(FramePoll::Positioned { .. }));
            frames.push(frame);
            end
        }
    });
    let event = |id: usize| {
        Ok(FramePoll::Positioned {
            id: id.to_string(),
            data: EVENT_DATA.to_owned(),
        })
    };
    assert_eq!(
        frames,
        [event(0), event(1), event(2), Ok(FramePoll::Closed)]
    );
    Ok(())
}

/// Every read path, run on its own thread and failed after ten seconds: a
/// read that misframes a body may block, and must fail rather than hang.
#[test]
fn chunked_replies_and_events_reach_every_read_path_intact() -> Result {
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(read_paths().map_err(|error| error.to_string()));
    });
    Ok(finished.recv_timeout(Duration::from_secs(10))??)
}

fn read_paths() -> Result {
    let (_peer, feeds, mut connection) = service()?;
    let request = WireRequest::new(
        Operation::Catalog(CatalogOperation::ProjectList),
        None,
        None,
    )?;
    let blocking = connection.call(&request)?;
    assert_eq!(
        (blocking.status, blocking.body.as_slice()),
        (200, JSON.as_bytes())
    );
    assert!(connection.begin_read(&request)?.is_none());
    let mut incremental = Ok(None);
    settled(|| {
        incremental = connection.poll_read();
        !matches!(incremental, Ok(None))
    });
    let incremental = incremental?.ok_or("the incremental read never completed")?;
    assert_eq!(incremental.body.as_slice(), JSON.as_bytes());

    // The subscription the TUI's event reader opens and blocks on.
    Events::subscribe(&mut connection);
    assert!(Events::subscribed(&connection));
    three_events(&feeds, || Ok(Events::wait_frame(&mut connection)?))?;
    // The incremental reconnect, which hands its socket on mid-chunk.
    let mut opened = connection.begin_reconnect();
    settled(|| {
        if matches!(opened, Ok(None)) {
            opened = connection.poll_reconnect();
        }
        !matches!(opened, Ok(None))
    });
    assert_eq!(opened?, Some(true), "the reconnect never installed");
    three_events(&feeds, || Ok(connection.poll_frame()?))
}
