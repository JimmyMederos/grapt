//! What a running command has shown so far, shared with a caller that may
//! leave before it ends.
use std::sync::Mutex;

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

    pub(super) fn stdout(&self, bytes: &[u8]) {
        lock(&self.out).push(bytes);
    }

    pub(super) fn stderr(&self, bytes: &[u8]) {
        lock(&self.err).push(bytes);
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
