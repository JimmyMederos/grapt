//! A paused Tokio clock that stands still while a test uses real sockets.
//!
//! A paused clock jumps to its next timer whenever the runtime has nothing to
//! run, even with bytes on their way over loopback. Linux delivers those
//! within the send; macOS delivers them later, so there the jump spends a
//! request's allowance before its reply can arrive.
use std::sync::mpsc::{channel, Sender};
use std::time::Duration;

/// The longest a clock is held, in real time: a test whose peer never answers
/// then ends on its own timeouts instead of hanging.
const HELD_AT_MOST: Duration = Duration::from_secs(180);

/// Until dropped, only [`tokio::time::advance`] moves the paused clock.
pub struct HeldClock {
    _held: Sender<()>,
}

impl HeldClock {
    pub fn hold() -> Self {
        let (held, released) = channel();
        // Tokio does not advance a paused clock while a blocking task runs.
        drop(tokio::task::spawn_blocking(move || {
            released.recv_timeout(HELD_AT_MOST)
        }));
        Self { _held: held }
    }
}
