//! The editor runs as its own foreground job on the terminal. That keeps
//! Ctrl+C and Ctrl+Z with the editor, and lets the whole job, including any
//! wrapper's descendants, be stopped with one signal to its process group.
use super::draft::DraftFile;
use crate::external_editor::EditorError;
use rustix::{
    process::{
        kill_process_group, waitid, waitpid, Pid, Signal, WaitId, WaitIdOptions, WaitOptions,
    },
    termios::{tcgetattr, tcgetpgrp, tcsetattr, tcsetpgrp, OptionalActions, Termios},
};
use std::{
    fs::File,
    os::unix::process::CommandExt,
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

const POLL: Duration = Duration::from_millis(50);
/// SIGKILL cannot be caught; a killed job is reaped within this bound.
const REAP_POLLS: u32 = 40;

/// Taking the foreground back from a background group stops the taker with
/// SIGTTOU unless the signal is blocked. The mask is this worker thread's
/// own; no other thread's signals change.
pub(super) fn block_terminal_stop() -> std::io::Result<()> {
    use nix::sys::signal::{pthread_sigmask, SigSet, SigmaskHow, Signal as Blocked};
    let mut set = SigSet::empty();
    set.add(Blocked::SIGTTOU);
    pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&set), None).map_err(std::io::Error::from)
}

/// The terminal as the launcher left it after the interface released it.
/// Dropping restores both the foreground group and every terminal mode, so a
/// raw-mode editor that was killed cannot leave the terminal raw.
pub(super) struct Launcher<'a> {
    terminal: &'a File,
    group: Pid,
    modes: Termios,
}

impl<'a> Launcher<'a> {
    pub(super) fn capture(terminal: &'a File) -> std::io::Result<Self> {
        Ok(Self {
            terminal,
            group: tcgetpgrp(terminal)?,
            modes: tcgetattr(terminal)?,
        })
    }
}

impl Drop for Launcher<'_> {
    fn drop(&mut self) {
        let _ = tcsetpgrp(self.terminal, self.group);
        let _ = tcsetattr(self.terminal, OptionalActions::Now, &self.modes);
    }
}

pub(super) enum Ended {
    Exited(i32),
    Signaled(i32),
    Cancelled,
}

/// The editor's process group. The wait only observes the leader's exit and
/// leaves it unreaped, so the group id stays owned: dropping it kills every
/// member still alive while no other group can hold that id, then reaps the
/// leader.
pub(super) struct Job {
    group: Pid,
}

impl Job {
    pub(super) fn start(
        editor: &str,
        draft: &DraftFile,
        terminal: &File,
    ) -> Result<Self, EditorError> {
        let input = terminal.try_clone().map_err(EditorError::Spawn)?;
        // The shell splits the editor's own arguments; the path is passed apart
        // from that text, so it is never reinterpreted.
        let child = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("exec {editor} \"$@\""))
            .arg(editor)
            .arg(draft.path())
            .stdin(Stdio::from(input))
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .process_group(0)
            .spawn()
            .map_err(EditorError::Spawn)?;
        let job = Self {
            group: Pid::from_child(&child),
        };
        job.foreground(terminal).map_err(EditorError::Spawn)?;
        Ok(job)
    }

    /// Give the job the terminal, and continue it in case it already read
    /// the terminal from the background and was stopped for it.
    fn foreground(&self, terminal: &File) -> std::io::Result<()> {
        tcsetpgrp(terminal, self.group)?;
        kill_process_group(self.group, Signal::CONT)?;
        Ok(())
    }

    pub(super) fn wait(&self, cancel: &AtomicBool, terminal: &File) -> Result<Ended, EditorError> {
        loop {
            // One query sees an exit or a stop without consuming either: a
            // stop-only query fails once the leader has exited.
            let changed = waitid(
                WaitId::Pid(self.group),
                WaitIdOptions::EXITED
                    | WaitIdOptions::STOPPED
                    | WaitIdOptions::NOHANG
                    | WaitIdOptions::NOWAIT,
            )
            .map_err(|error| EditorError::Wait(error.into()))?;
            match changed {
                // The interface has no job control to resume a suspended
                // editor from: consume the stop and refuse it by continuing.
                Some(status) if status.stopped() => {
                    let _ = waitid(
                        WaitId::Pid(self.group),
                        WaitIdOptions::STOPPED | WaitIdOptions::NOHANG,
                    );
                    let _ = self.foreground(terminal);
                }
                Some(status) => {
                    if let Some(code) = status.exit_status() {
                        return Ok(Ended::Exited(code));
                    }
                    return Ok(Ended::Signaled(status.terminating_signal().unwrap_or(0)));
                }
                None => {}
            }
            if cancel.load(Ordering::Acquire) {
                return Ok(Ended::Cancelled);
            }
            std::thread::sleep(POLL);
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // The leader is not reaped yet, so this id still names only this job.
        let _ = kill_process_group(self.group, Signal::KILL);
        for _ in 0..REAP_POLLS {
            match waitpid(Some(self.group), WaitOptions::NOHANG) {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) => std::thread::sleep(POLL),
            }
        }
    }
}
