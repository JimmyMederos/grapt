//! What a running command has shown so far, shared with a caller that may
//! leave before it ends.
use std::sync::Mutex;
use std::time::Duration;

use grapt_types::RealizedEnforcement;
use tokio::sync::watch;

use super::native_failure::Stderr;
use crate::tools::lock;

/// The end of each stream kept for a command that went to the background. Both
/// fit the input that wakes its Session; the whole capture is its artifact.
const STREAM_BYTES: usize = 16 * 1_024;

pub(in crate::tools) struct Live {
    /// Set once the command runs, inside its sandbox if it has one.
    enforcement: watch::Sender<Option<RealizedEnforcement>>,
    out: Mutex<Stderr>,
    err: Mutex<Stderr>,
    /// How long the call waited for a command that may not go on without it.
    called_in: watch::Sender<Option<u64>>,
}

/// Both streams as they stand, private values masked.
pub(in crate::tools) struct Shown {
    pub(in crate::tools) stdout: String,
    pub(in crate::tools) stderr: String,
    /// Whether either stream carried more than is shown.
    pub(in crate::tools) omits: bool,
}

impl Live {
    pub(in crate::tools) fn new(credentials: &[String]) -> Self {
        Self {
            enforcement: watch::channel(None).0,
            out: Mutex::new(Stderr::keeping(credentials, "stdout", STREAM_BYTES)),
            err: Mutex::new(Stderr::keeping(credentials, "stderr", STREAM_BYTES)),
            called_in: watch::channel(None).0,
        }
    }

    /// End the command as one that ran out of the `waited_ms` its call gave it.
    pub(in crate::tools) fn call_in(&self, waited_ms: u64) {
        self.called_in.send_replace(Some(waited_ms));
    }

    /// Resolves with the limit the command has reached: `lifetime_ms` from
    /// now, or its call's once it is called in.
    pub(super) async fn limit_reached(live: Option<&Self>, lifetime_ms: u64) -> u64 {
        let called_in = async {
            if let Some(live) = live {
                let mut called_in = live.called_in.subscribe();
                called_in.mark_changed();
                while called_in.changed().await.is_ok() {
                    let waited_ms = *called_in.borrow_and_update();
                    if let Some(waited_ms) = waited_ms {
                        return waited_ms;
                    }
                }
            }
            std::future::pending().await
        };
        tokio::select! {
            biased;
            waited_ms = called_in => waited_ms,
            () = tokio::time::sleep(Duration::from_millis(lifetime_ms)) => lifetime_ms,
        }
    }

    pub(super) fn begin(&self, enforcement: RealizedEnforcement) {
        self.enforcement.send_replace(Some(enforcement));
    }

    /// Resolves once the command runs, however long that takes; never for one
    /// that could not be started.
    pub(in crate::tools) async fn started(&self) {
        let mut enforcement = self.enforcement.subscribe();
        if enforcement.wait_for(Option::is_some).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// The containment the running command is held by.
    pub(in crate::tools) fn enforcement(&self) -> Option<RealizedEnforcement> {
        self.enforcement.borrow().clone()
    }

    pub(in crate::tools) fn stdout(&self, bytes: &[u8]) {
        lock(&self.out).push(bytes);
    }

    pub(super) fn stderr(&self, bytes: &[u8]) {
        lock(&self.err).push(bytes);
    }

    /// The command has ended: what was held back as the start of a private
    /// value is shown, masked.
    pub(in crate::tools) fn finish(&self) {
        lock(&self.out).finish();
        lock(&self.err).finish();
    }

    pub(in crate::tools) fn shown(&self) -> Shown {
        let (out, err) = (lock(&self.out), lock(&self.err));
        Shown {
            stdout: out.so_far(),
            stderr: err.so_far(),
            omits: out.omits() || err.omits(),
        }
    }
}
