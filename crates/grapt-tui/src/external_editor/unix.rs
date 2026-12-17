//! The worker owns the draft file and the editor job; the frame loop owns the
//! terminal and the input hold.
mod draft;
mod job;

use super::EditorError;
use crate::console::Access;
use crate::notify::Notifier;
use crate::output::TerminalOutput;
use crate::startup_input::{Held, Input};
use std::{
    fs::OpenOptions,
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
    /// a refusal the terminal is taken back here and input is resumed. While
    /// the editor owns the terminal, `notifier` writes nothing to it.
    pub(crate) fn start(
        &mut self,
        draft: String,
        input: &Input,
        wake: &mpsc::SyncSender<()>,
        notifier: &mut Notifier,
    ) -> Result<(), EditorError> {
        let editor = editor_command().ok_or(EditorError::Unset)?;
        self.start_with(Worker { editor, run: edit }, draft, (input, wake), notifier)
    }

    fn start_with(
        &mut self,
        worker: Worker,
        draft: String,
        (input, wake): (&Input, &mpsc::SyncSender<()>),
        notifier: &mut Notifier,
    ) -> Result<(), EditorError> {
        if self.0.is_some() {
            return Ok(());
        }
        let held = input.hold()?;
        let mut output = TerminalOutput::for_restore();
        if let Err(error) = crate::console::release(&mut output) {
            let _ = crate::console::enter(&mut output);
            return Err(EditorError::Release(error));
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let (sender, result) = mpsc::sync_channel(1);
        let (stop, wake) = (cancel.clone(), wake.clone());
        let spawned = std::thread::Builder::new()
            .name("tui-r-editor".into())
            .spawn(move || {
                let _ = sender.send((worker.run)(&worker.editor, &draft, &stop));
                let _ = wake.try_send(());
            });
        if let Err(error) = spawned {
            let _ = crate::console::enter(&mut output);
            return Err(EditorError::Spawn(error));
        }
        notifier.lend();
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
    /// Call once the terminal is taken back: input resumes and the lines
    /// `notifier` held while the editor ran are sent, unless the console is
    /// already closing.
    pub(crate) fn resume_input(
        self,
        notifier: &mut Notifier,
        access: &Access,
    ) -> Result<String, EditorError> {
        drop(self.held);
        access.with_output(|| notifier.reclaim());
        self.result
    }
}

/// The editor command and the function that runs it on the draft.
struct Worker {
    editor: String,
    run: fn(&str, &str, &AtomicBool) -> Result<String, EditorError>,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::{APPROVAL_WAITING, QUESTION_WAITING};

    fn edited(_: &str, draft: &str, _: &AtomicBool) -> Result<String, EditorError> {
        Ok(format!("{draft} edited"))
    }

    #[test]
    fn alerts_stay_off_the_terminal_from_the_editor_start_until_it_is_taken_back(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let input = Input::parking();
        let (wake, woke) = mpsc::sync_channel(1);
        let mut notifier = Notifier::new(true);
        let mut slot = Slot::default();
        let worker = Worker {
            editor: "fixture".into(),
            run: edited,
        };
        slot.start_with(worker, "draft".into(), (&input, &wake), &mut notifier)?;
        let mut output = Vec::new();
        notifier.emit_to(APPROVAL_WAITING, &mut output)?;
        assert!(output.is_empty(), "an alert reached the editor's terminal");
        woke.recv_timeout(Duration::from_secs(10))?;
        let finished = slot.finished().ok_or("the editor did not finish")?;
        let access = Access::default();
        assert_eq!(
            finished.resume_input(&mut notifier, &access)?,
            "draft edited"
        );
        notifier.emit_to(QUESTION_WAITING, &mut output)?;
        assert!(
            !output.is_empty(),
            "alerts stayed held after the terminal came back"
        );
        Ok(())
    }

    #[test]
    fn a_closing_console_gets_no_alerts_when_the_editor_finishes(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let input = Input::parking();
        let (wake, woke) = mpsc::sync_channel(1);
        let mut notifier = Notifier::new(true);
        let mut slot = Slot::default();
        let worker = Worker {
            editor: "fixture".into(),
            run: edited,
        };
        slot.start_with(worker, "draft".into(), (&input, &wake), &mut notifier)?;
        woke.recv_timeout(Duration::from_secs(10))?;
        let finished = slot.finished().ok_or("the editor did not finish")?;
        let access = Access::default();
        access.close();
        assert_eq!(
            finished.resume_input(&mut notifier, &access)?,
            "draft edited"
        );
        let mut output = Vec::new();
        notifier.emit_to(QUESTION_WAITING, &mut output)?;
        assert!(output.is_empty(), "an alert reached a closing console");
        Ok(())
    }
}
