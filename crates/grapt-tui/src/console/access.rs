//! A closing console skips output cleanup. The independent input guards
//! still hand back the original line discipline and native input mode.
use std::{cell::Cell, io::Write, sync::mpsc, time::Duration};

#[derive(Debug, Default)]
pub struct Access {
    closing: Cell<bool>,
}

impl Access {
    pub fn close(&self) {
        self.closing.set(true);
    }

    /// Whether this console is on its way out.
    ///
    /// Callers need it to tell a startup refusal, which must be seen, from a
    /// close-path diagnostic, which must never delay the exit.
    pub fn is_closing(&self) -> bool {
        self.closing.get()
    }

    pub fn with_output(&self, operation: impl FnOnce()) {
        if !self.closing.get() {
            operation();
        }
    }

    /// Report a diagnostic, waiting at most `wait` for stderr to take it.
    ///
    /// No exit may be held open by output. stderr is often a pipe, and a
    /// reader that stopped draining it blocks `write` until the pipe is read or
    /// the process dies. A thread does the write and the caller waits only as
    /// long as it can afford: losing a diagnostic is better than never exiting.
    ///
    /// This deliberately ignores the closing flag. Terminal output must be
    /// skipped once a close begins, but a lost terminal is often the reason the
    /// close began, and its diagnostic is the one worth keeping.
    pub fn report_within(&self, reason: &str, wait: Duration) {
        let line = format!("grapt-tui: {reason}\n");
        let (written, done) = mpsc::sync_channel(1);
        let writer = std::thread::Builder::new()
            .name("tui-r-report".into())
            .spawn(move || {
                let _ = std::io::stderr().write_all(line.as_bytes());
                let _ = written.send(());
            });
        if writer.is_ok() {
            let _ = done.recv_timeout(wait);
        }
    }
}

#[derive(Debug)]
pub struct Restore<'a, W: Write> {
    access: &'a Access,
    sink: W,
}

impl<'a, W: Write> Restore<'a, W> {
    pub fn new(access: &'a Access, sink: W) -> Self {
        Self { access, sink }
    }
}

impl<W: Write> Drop for Restore<'_, W> {
    fn drop(&mut self) {
        // On Unix the line discipline comes back by ioctl, which no output
        // queue can hold, so it is restored even when the console is closing
        // or its output is lost. The escape sequences after it are written
        // through a bounded sink, a best effort that never waits on a reader.
        #[cfg(unix)]
        let _ = crossterm::terminal::disable_raw_mode();
        self.access.with_output(|| {
            let _ = release(&mut self.sink);
        });
    }
}

/// Take the terminal: raw mode, the alternate screen and every input mode the
/// interface reads. [`release`] undoes exactly this set.
pub fn enter(sink: &mut impl Write) -> std::io::Result<()> {
    crossterm::terminal::enable_raw_mode()?;
    write_enter_modes(sink)
}

fn write_enter_modes(sink: &mut impl Write) -> std::io::Result<()> {
    // Request click/wheel (?1000h), button-event drag (?1002h) and SGR
    // coordinates (?1006h) rather than crossterm's EnableMouseCapture or
    // all-motion hover (?1003h). Hover motion is unused and floods ConPTY's
    // 4 KiB VT input buffer when the pointer moves across the window; on
    // Windows, crossterm's mouse command also clobbers VT input flags.
    crossterm::execute!(
        sink,
        crossterm::terminal::BeginSynchronizedUpdate,
        crossterm::terminal::EnterAlternateScreen,
        crossterm::event::EnableBracketedPaste,
        crossterm::event::EnableFocusChange,
        crossterm::style::Print("\x1b[?1000h\x1b[?1002h\x1b[?1006h"),
        crossterm::style::Print(DISABLE_ALTERNATE_SCROLL),
        crossterm::terminal::EndSynchronizedUpdate
    )
}

/// Hand the terminal back as the launcher left it. Every step runs even when
/// an earlier one fails; the first failure is reported. The sequences are
/// flushed once, so a bounded sink waits at most one bound for all of them.
fn queue_release_modes(sink: &mut impl Write) -> std::io::Result<()> {
    crossterm::queue!(
        sink,
        crossterm::terminal::BeginSynchronizedUpdate,
        crossterm::event::DisableBracketedPaste,
        crossterm::event::DisableFocusChange,
        crossterm::style::Print("\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l"),
        // Re-enable alternate scroll on the way out, so a terminal left
        // above the alternate screen keeps scrolling normally.
        crossterm::style::Print(RESTORE_ALTERNATE_SCROLL),
        crossterm::terminal::LeaveAlternateScreen,
        crossterm::cursor::Show,
        crossterm::terminal::EndSynchronizedUpdate
    )
}

pub fn release(sink: &mut impl Write) -> std::io::Result<()> {
    let raw = crossterm::terminal::disable_raw_mode();
    let modes = queue_release_modes(sink);
    let flushed = sink.flush();
    raw.and(modes).and(flushed)
}

/// Alternate scroll is one terminal mode, so both halves of its toggle live
/// here with the code that sequences them: the interface turns it off when it
/// enters, and restoration turns it back on.
pub const DISABLE_ALTERNATE_SCROLL: &str = "\x1b[?1007l";
pub const RESTORE_ALTERNATE_SCROLL: &str = "\x1b[?1007h";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_tracking_uses_button_events_instead_of_hover_motion() -> std::io::Result<()> {
        let mut entered = Vec::new();
        write_enter_modes(&mut entered)?;
        let entered = String::from_utf8_lossy(&entered);
        assert!(entered.contains("\x1b[?1000h"));
        assert!(entered.contains("\x1b[?1002h"));
        assert!(entered.contains("\x1b[?1006h"));
        assert!(
            !entered.contains("\x1b[?1003h"),
            "all-motion hover tracking must stay off"
        );

        let mut released = Vec::new();
        queue_release_modes(&mut released)?;
        let released = String::from_utf8_lossy(&released);
        assert!(released.contains("\x1b[?1000l"));
        assert!(released.contains("\x1b[?1002l"));
        assert!(released.contains("\x1b[?1003l"));
        assert!(released.contains("\x1b[?1006l"));
        Ok(())
    }
}
