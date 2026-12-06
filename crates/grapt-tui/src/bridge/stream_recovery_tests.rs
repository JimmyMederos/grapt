//! Stream recovery over a real hyper service on loopback. Each test's first
//! subscription overflows its frame bound, so the reader reports a loss the
//! backend has not taken yet when it asks for a replacement.
use super::*;
use crate::test_support::hyper_peer::{Feed, HyperPeer, Reply};
use crate::test_support::{opened, Profile, Result};
use grapt_api::{ProductHealth, PRODUCT_HEALTH_PATH};
use std::sync::atomic::AtomicUsize;
use std::sync::Mutex;
use std::time::Duration;

const SECRET: &str = "not-a-real-secret";
const CONNECTED: &str =
    "id: fixture-1\nevent: message\ndata: {\"id\":\"evt_connected\",\"type\":\"server.connected\",\"data\":{}}\n\n";

/// One subscription larger than any frame bound: the transport reports a gap.
fn overflow() -> Reply {
    Reply::Chunks(
        200,
        vec![format!("data: {}\n\n", "x".repeat(300 * 1024)).into_bytes()],
    )
}

/// A service whose subscriptions overflow while `overflowing` says so, and
/// open with a positioned connect after and stay open. `hold` parks the subscription with
/// that ordinal until the test releases it.
fn service(
    overflowing: usize,
    hold: Option<(usize, mpsc::Receiver<()>)>,
) -> Result<(HyperPeer, Arc<AtomicUsize>, Profile)> {
    let health = ProductHealth::new(12345, "r-restart", "fixture", SECRET)?.encoded()?;
    let subscriptions = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&subscriptions);
    let hold = Mutex::new(hold);
    let open = Mutex::new(Vec::new());
    let peer = HyperPeer::start(move |seen| {
        if seen.path == PRODUCT_HEALTH_PATH {
            return Reply::Chunks(200, vec![health.clone().into_bytes()]);
        }
        if seen.path != "/api/event" {
            return Reply::Chunks(200, vec![b"[]".to_vec()]);
        }
        let ordinal = counted.fetch_add(1, Ordering::AcqRel) + 1;
        if let Ok(mut held) = hold.lock() {
            if held.as_ref().is_some_and(|(at, _)| *at == ordinal) {
                if let Some((_, release)) = held.take() {
                    let _ = release.recv_timeout(Duration::from_secs(5));
                }
            }
        }
        if ordinal <= overflowing {
            overflow()
        } else {
            let (feed, reply) = Feed::open_with(CONNECTED.as_bytes());
            if let Ok(mut open) = open.lock() {
                open.push(feed);
            }
            reply
        }
    })?;
    let profile = Profile::new()?;
    profile.publish_at(peer.address, SECRET, false)?;
    Ok((peer, subscriptions, profile))
}

fn settle(mut ready: impl FnMut() -> bool) -> bool {
    for _ in 0..5_000 {
        if ready() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    false
}

/// Drive the replacement until it installs, or report what it did instead.
fn installed(bridge: &mut Bridge) -> Result {
    let mut result = bridge.poll_reconnect();
    let done = settle(|| {
        if matches!(result, Ok(None)) {
            result = bridge.poll_reconnect();
        }
        !matches!(result, Ok(None))
    });
    match result {
        Ok(Some(true)) if done => Ok(()),
        other => Err(format!("the replacement never installed: {other:?}").into()),
    }
}

/// The fresh stream reports no loss and stays attached. A loss is checked
/// ahead of the catalog gate, so a stale one would surface at the first poll.
fn no_loss(bridge: &mut Bridge) -> Result {
    for _ in 0..300 {
        let frame = bridge.poll_frame()?;
        assert_ne!(frame, FramePoll::Gap, "a loss on a stream already left");
        assert!(bridge.subscribed(), "the fresh stream went away: {frame:?}");
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

#[test]
fn a_loss_on_a_stream_already_left_is_not_reported_against_its_replacement() -> Result {
    let (_peer, subscriptions, profile) = service(1, None)?;
    let mut bridge = opened(&profile)?;
    assert!(
        settle(|| bridge.frames_waiting()),
        "the first stream never overflowed"
    );
    // Replaced before the loss was taken, as a client retiring the stream does.
    assert_eq!(bridge.begin_reconnect()?, None);
    installed(&mut bridge)?;
    assert_eq!(subscriptions.load(Ordering::Acquire), 2);
    no_loss(&mut bridge)
}

#[test]
fn a_refused_replacement_that_overflows_too_still_recovers_without_a_stale_loss() -> Result {
    let (release, parked) = mpsc::channel();
    let (_peer, subscriptions, profile) = service(2, Some((2, parked)))?;
    let mut bridge = opened(&profile)?;
    assert!(
        settle(|| bridge.frames_waiting()),
        "the first stream never overflowed"
    );
    assert_eq!(bridge.begin_reconnect()?, None);
    assert!(settle(|| subscriptions.load(Ordering::Acquire) == 2));
    // The selection moves while the replacement is mid-handshake, so its
    // barrier is refused; it then overflows too.
    bridge.retire_stream();
    release.send(())?;
    installed(&mut bridge)?;
    assert_eq!(subscriptions.load(Ordering::Acquire), 3);
    no_loss(&mut bridge)
}
