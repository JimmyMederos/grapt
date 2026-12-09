//! The worker owns the draft file and the editor job; the frame loop owns the
//! terminal and the input hold.
mod draft;
mod job;

use super::EditorError;
use crate::startup_input::{Held, Input};
use std::{
    fs::OpenOptions,
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::Duration,
};

/// Long enough for the worker to stop the job, reap it and restore the
/// terminal; every step it takes after a cancel is bounded.
const CANCEL_WAIT: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(crate) struct Slot(Option<Session>);

struct Session {
    result: mpsc::Receiver<Result<String, EditorError>>,
    cancel: Arc<AtomicBool>,
    held: Held,
}

/// The editor's outcome, still holding terminal input. Take the terminal back
/// first, then call [`Finished::resume_input`], so the first key read after
/// the editor is decoded in raw mode.
pub(crate) struct Finished {
    result: Result<String, EditorError>,
    held: Held,
}

impl Slot {
    pub(crate) fn active(&self) -> bool {
        self.0.is_some()
    }

    /// Park input, release the terminal and start the editor on `draft`. On
    /// a refusal the terminal is taken back here and input is resumed.
    pub(crate) fn start(
        &mut self,
        draft: String,
        input: &Input,
        wake: &mpsc::SyncSender<()>,
    ) -> Result<(), EditorError> {
        if self.0.is_some() {
            return Ok(());
        }
        let editor = editor_command().ok_or(EditorError::Unset)?;
        let held = input.hold()?;
        if let Err(error) = crate::console::release(&mut io::stdout()) {
            let _ = crate::console::enter(&mut io::stdout());
            return Err(EditorError::Release(error));
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let (sender, result) = mpsc::sync_channel(1);
        let (stop, wake) = (cancel.clone(), wake.clone());
        let spawned = std::thread::Builder::new()
            .name("tui-r-editor".into())
            .spawn(move || {
                let _ = sender.send(edit(&editor, &draft, &stop));
                let _ = wake.try_send(());
            });
        if let Err(error) = spawned {
            let _ = crate::console::enter(&mut io::stdout());
            return Err(EditorError::Spawn(error));
        }
        self.0 = Some(Session {
            result,
            cancel,
            held,
        });
        Ok(())
    }

    pub(crate) fn finished(&mut self) -> Option<Finished> {
        let result = match self.0.as_ref()?.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => Err(EditorError::WorkerStopped),
        };
        let session = self.0.take()?;
        Some(Finished {
            result,
            held: session.held,
        })
    }

    /// The interface is closing: stop the editor job and wait for the worker
    /// to hand the terminal back as the launcher left it.
    pub(crate) fn cancel(&mut self) {
        if let Some(session) = self.0.take() {
            session.cancel.store(true, Ordering::Release);
            let _ = session.result.recv_timeout(CANCEL_WAIT);
        }
    }
}

/// An unwinding frame loop stops the editor like a close does.
impl Drop for Slot {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Finished {
    pub(crate) fn resume_input(self) -> Result<String, EditorError> {
        drop(self.held);
        self.result
    }
}

/// `$VISUAL` wins over `$EDITOR`; either may carry arguments, as in
/// `code --wait`. Both are the user's own environment, not repository input.
fn editor_command() -> Option<String> {
    ["VISUAL", "EDITOR"]
        .into_iter()
        .filter_map(std::env::var_os)
        .filter_map(|value| value.into_string().ok())
        .map(|value| value.trim().to_owned())
        .find(|value| !value.is_empty())
}

/// The job is stopped and reaped, then the terminal's foreground group and
/// modes are restored, before the draft is read back; the draft directory is
/// removed last. Each step runs on success, refusal and cancel alike.
fn edit(editor: &str, draft: &str, cancel: &AtomicBool) -> Result<String, EditorError> {
    job::block_terminal_stop().map_err(EditorError::Spawn)?;
    let file = draft::DraftFile::create(draft).map_err(EditorError::Draft)?;
    let terminal = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(EditorError::Spawn)?;
    let launcher = job::Launcher::capture(&terminal).map_err(EditorError::Spawn)?;
    let ended =
        job::Job::start(editor, &file, &terminal).and_then(|editor| editor.wait(cancel, &terminal));
    drop(launcher);
    match ended? {
        job::Ended::Exited(0) => file.read(),
        job::Ended::Exited(code) => Err(EditorError::ExitCode(code)),
        job::Ended::Signaled(signal) => Err(EditorError::Signaled(signal)),
        job::Ended::Cancelled => Err(EditorError::Cancelled),
    }
}
