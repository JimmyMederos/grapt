//! Finishing what a deletion leaves owed: its files, its restore journal
//! entries, and its text in the database file.
//!
//! One thread does this for the whole process, so deletions that arrive while
//! it works share one rewrite. What it cannot finish stays recorded on disk,
//! and the next start resumes it.
use super::ServerApplication;
use grapt_engine::checkpoint::{FileRestoreJournal, RESTORE_JOURNALS};
use grapt_session::inbox::InboxGateway;
use grapt_session::{Owing, SessionLifecycleError};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::gateway::GatewayError;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// How long a deletion waits for the database file to be rewritten.
const WAIT: Duration = Duration::from_secs(5);

/// The pause after an unfinished attempt, doubled each time up to the last.
const FIRST_PAUSE: Duration = Duration::from_millis(50);
const LONGEST_PAUSE: Duration = Duration::from_secs(60);

/// Dropped once the database file holds nothing deleted before it was sent.
type Waiter = SyncSender<()>;

/// The way to the thread that finishes deletions, started by the first.
#[derive(Debug, Default)]
pub(crate) struct Eraser(OnceLock<Option<Sender<Waiter>>>);

#[derive(Debug, thiserror::Error)]
enum FinishError {
    #[error(transparent)]
    Gateway(#[from] GatewayError),
    #[error(transparent)]
    Erase(#[from] SessionLifecycleError),
}

impl ServerApplication {
    /// Finish the deletion that has just committed, and wait a while for the
    /// database file to be free of it.
    pub(crate) fn finish_erasure(&self) {
        let (waiter, rewritten) = mpsc::sync_channel(1);
        let eraser = self.coordination.eraser.0.get_or_init(|| self.eraser());
        let sent = eraser
            .as_ref()
            .is_some_and(|work| work.send(waiter).is_ok());
        if sent && rewritten.recv_timeout(WAIT) == Err(RecvTimeoutError::Timeout) {
            report("the database file is still in use; the deleted text leaves it shortly");
        }
    }

    /// Finish what an earlier process left owed, in the background.
    pub(crate) fn resume_erasures(&self) {
        match self.executor.artifacts().owed() {
            Ok(owed) if owed.is_empty() => {}
            Ok(_) => {
                let eraser = self.coordination.eraser.0.get_or_init(|| self.eraser());
                if let Some(work) = eraser {
                    // A thread that has stopped had its gateway closed.
                    let _stopped = work.send(mpsc::sync_channel(1).0);
                }
            }
            Err(error) => report(format_args!("deletions left unfinished: {error}")),
        }
    }

    fn eraser(&self) -> Option<Sender<Waiter>> {
        let work = Work {
            gateway: self.control_gateway(),
            artifacts: Arc::new(self.executor.artifacts().shared_clone()),
            journals: self.service_root.join(RESTORE_JOURNALS),
        };
        let (sender, deletions) = mpsc::channel();
        let started = std::thread::Builder::new()
            .name("grapt-erasure".to_owned())
            .spawn(move || work.run(&deletions));
        match started {
            Ok(_detached) => Some(sender),
            Err(error) => {
                report(format_args!(
                    "a deletion finishes at the next start: {error}"
                ));
                None
            }
        }
    }
}

fn report(message: impl std::fmt::Display) {
    crate::diagnostics::report(format!("session deletion: {message}"));
}

struct Work {
    gateway: InboxGateway,
    artifacts: Arc<FilesystemArtifactStore>,
    journals: PathBuf,
}

impl Work {
    /// Serve deletions until the application or its store is gone.
    fn run(&self, deletions: &Receiver<Waiter>) {
        let mut waiting = Vec::new();
        let mut pause = None;
        let mut reported = false;
        loop {
            let next = match pause {
                Some(pause) => deletions.recv_timeout(pause),
                None => deletions.recv().map_err(RecvTimeoutError::from),
            };
            match next {
                Ok(waiter) => {
                    waiting.push(waiter);
                    pause = None;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            waiting.extend(deletions.try_iter());
            let owing = match self.attempt() {
                Ok(owing) => owing,
                Err(FinishError::Gateway(GatewayError::Closed)) => return,
                Err(error) => {
                    if !std::mem::replace(&mut reported, true) {
                        report(format_args!("not finished yet, trying again: {error}"));
                    }
                    Owing::Rows
                }
            };
            if owing != Owing::Rows {
                waiting.clear();
            }
            pause = (owing != Owing::Nothing).then(|| {
                pause.map_or(FIRST_PAUSE, |pause: Duration| {
                    pause.saturating_mul(2).min(LONGEST_PAUSE)
                })
            });
            reported &= owing != Owing::Nothing;
        }
    }

    fn attempt(&self) -> Result<Owing, FinishError> {
        let artifacts = Arc::clone(&self.artifacts);
        let journals = self.journals.clone();
        let owing = self.gateway.exclusive_blocking(move |inbox| {
            grapt_session::finish_erasure(inbox.store_mut(), &artifacts, || {
                FileRestoreJournal::forget_all(&journals, |digest| artifacts.is_gone(digest))
                    .map_err(std::io::Error::other)
            })
        })??;
        Ok(owing)
    }
}
