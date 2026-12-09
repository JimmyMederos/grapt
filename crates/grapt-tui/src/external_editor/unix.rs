//! The worker owns the draft file and the editor process; the frame loop owns
//! the terminal and the input hold.
use super::EditorError;
use crate::startup_input::{Held, Input};
use std::{
    fs::{DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::Duration,
};

const POLL: Duration = Duration::from_millis(50);
const CANCEL_WAIT: Duration = Duration::from_secs(1);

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

    /// The interface is closing: stop the editor and wait briefly for it, so
    /// no editor is left drawing on a terminal nobody restores.
    pub(crate) fn cancel(&mut self) {
        if let Some(session) = self.0.take() {
            session.cancel.store(true, Ordering::Release);
            let _ = session.result.recv_timeout(CANCEL_WAIT);
        }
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

fn edit(editor: &str, draft: &str, cancel: &AtomicBool) -> Result<String, EditorError> {
    let file = DraftFile::create(draft).map_err(EditorError::Draft)?;
    let terminal = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(EditorError::Spawn)?;
    // The shell splits the editor's own arguments; the path is passed apart
    // from that text, so it is never reinterpreted. `exec` makes the editor
    // the child itself, so a cancel stops the editor and not only its shell.
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("exec {editor} \"$@\""))
        .arg(editor)
        .arg(&file.path)
        .stdin(Stdio::from(terminal))
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(EditorError::Spawn)?;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(EditorError::Wait)? {
            break status;
        }
        if cancel.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(EditorError::WorkerStopped);
        }
        std::thread::sleep(POLL);
    };
    if !status.success() {
        return Err(EditorError::Failed(status));
    }
    file.read()
}

/// A private directory holding one draft file; dropping it removes both and
/// anything the editor left beside them, such as swap or backup files.
struct DraftFile {
    directory: PathBuf,
    path: PathBuf,
}

impl DraftFile {
    fn create(draft: &str) -> io::Result<Self> {
        let base = std::env::temp_dir();
        for attempt in 0..64_u32 {
            let directory = base.join(format!("grapt-draft-{}-{attempt}", std::process::id()));
            match DirBuilder::new().mode(0o700).create(&directory) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
            let file = Self {
                path: directory.join("draft.md"),
                directory,
            };
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&file.path)?
                .write_all(draft.as_bytes())?;
            return Ok(file);
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no unused private draft directory",
        ))
    }

    /// Editors may replace the file rather than rewrite it, so it is opened
    /// by path only after the editor has ended.
    fn read(&self) -> Result<String, EditorError> {
        // Room for the draft and one CRLF, plus one byte that proves overflow.
        let ceiling = crate::MAX_DRAFT + 2;
        let mut bytes = Vec::new();
        File::open(&self.path)
            .and_then(|file| file.take(ceiling as u64 + 1).read_to_end(&mut bytes))
            .map_err(EditorError::Read)?;
        if bytes.len() > ceiling {
            return Err(EditorError::TooLarge);
        }
        let text = String::from_utf8(bytes).map_err(EditorError::NotText)?;
        let text = trim_final_newline(text);
        if text.len() > crate::MAX_DRAFT {
            return Err(EditorError::TooLarge);
        }
        Ok(text)
    }
}

impl Drop for DraftFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// Editors end files with a newline the draft never had.
fn trim_final_newline(mut text: String) -> String {
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::trim_final_newline;

    #[test]
    fn only_one_final_line_ending_is_removed() {
        assert_eq!(trim_final_newline("a\n".into()), "a");
        assert_eq!(trim_final_newline("a\r\n".into()), "a");
        assert_eq!(trim_final_newline("a\n\n".into()), "a\n");
        assert_eq!(trim_final_newline("a".into()), "a");
        assert_eq!(trim_final_newline(String::new()), "");
    }
}
