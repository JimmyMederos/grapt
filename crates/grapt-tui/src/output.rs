//! Keep ANSI frame fragments together through Ratatui's internal cursor flushes,
//! and bound interactive TTY writes so a full output queue cannot stall signals.
use std::{
    cell::Cell,
    io::{self, Write},
    time::Duration,
};

/// How long one flush may wait for a terminal that is not reading.
const FRAME_FLUSH: Duration = Duration::from_millis(50);
const RESTORE_FLUSH: Duration = Duration::from_millis(100);
const NOTICE_FLUSH: Duration = Duration::from_millis(20);
/// Bytes a stalled terminal may hold queued before a write is refused.
#[cfg(unix)]
const MAX_QUEUED_BYTES: usize = 4 * 1024 * 1024;
#[cfg(unix)]
const RETRY_SLICE: Duration = Duration::from_millis(2);

pub struct Batch {
    enabled: bool,
    active: Cell<bool>,
    /// The terminal last refused output only because it is not reading yet;
    /// the refused bytes wait in its bounded queue for a later flush.
    stalled: Cell<bool>,
}

impl Batch {
    pub fn terminal() -> Self {
        // Legacy console commands require flushing before their Win32 effects.
        #[cfg(windows)]
        let enabled = crossterm::ansi_support::supports_ansi();
        #[cfg(not(windows))]
        let enabled = true;
        Self::new(enabled)
    }

    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            active: Cell::new(false),
            stalled: Cell::new(false),
        }
    }

    /// Whether frames wait for a terminal that is not reading yet.
    pub fn stalled(&self) -> bool {
        self.stalled.get()
    }

    /// Note how the terminal took `result`: a stall holds until a flush
    /// succeeds, and any other failure replaces it.
    fn note<T>(&self, result: io::Result<T>) -> io::Result<T> {
        if let Err(error) = &result {
            self.stalled.set(is_stalled_error(error));
        }
        result
    }

    pub fn begin(&self) -> Frame<'_> {
        self.active.set(self.enabled);
        Frame(self)
    }
}

pub struct Frame<'a>(&'a Batch);
impl Drop for Frame<'_> {
    fn drop(&mut self) {
        self.0.active.set(false);
    }
}

pub struct Output<'a, W> {
    inner: W,
    bytes: &'a Cell<u64>,
    batch: &'a Batch,
}

impl<'a, W> Output<'a, W> {
    pub fn new(inner: W, bytes: &'a Cell<u64>, batch: &'a Batch) -> Self {
        Self {
            inner,
            bytes,
            batch,
        }
    }
}

impl<W: Write> Write for Output<'_, W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let written = self.batch.note(self.inner.write(buffer))?;
        self.bytes
            .set(self.bytes.get().saturating_add(written as u64));
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.batch.active.get() {
            Ok(())
        } else {
            let flushed = self.batch.note(self.inner.flush());
            if flushed.is_ok() {
                self.batch.stalled.set(false);
            }
            flushed
        }
    }
}

/// Whether `error` is a terminal that is not reading yet, not one that is gone.
pub fn is_stalled_error(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock
}

/// The interactive terminal, written through a bounded queue on Unix.
///
/// A terminal whose reader stopped draining fills the kernel's output queue,
/// and a blocking write would then hold the frame loop, and with it every
/// signal, until someone reads. On Unix this sink opens its own non-blocking
/// handle to stdout's terminal, so the descriptor stdin shares keeps its
/// blocking mode, and a flush waits at most its bound. What the terminal did
/// not take stays queued, in order, for a later flush.
#[derive(Debug)]
pub struct TerminalOutput {
    inner: Inner,
}

#[derive(Debug)]
enum Inner {
    #[cfg(unix)]
    Bounded(Bounded),
    Blocking(io::BufWriter<io::Stdout>),
}

impl TerminalOutput {
    /// Frames: a stalled frame is finished by a later one.
    pub fn for_frames() -> Self {
        Self::open(FRAME_FLUSH)
    }

    /// Restoration on the way out, which never waits on a reader.
    pub fn for_restore() -> Self {
        Self::open(RESTORE_FLUSH)
    }

    /// A notification, which may not delay the frame loop.
    pub fn for_notice() -> Self {
        Self::open(NOTICE_FLUSH)
    }

    fn open(bound: Duration) -> Self {
        #[cfg(unix)]
        if let Some(file) = terminal_device() {
            return Self {
                inner: Inner::Bounded(Bounded {
                    file,
                    queued: Vec::new(),
                    bound,
                }),
            };
        }
        #[cfg(not(unix))]
        let _ = bound;
        Self {
            inner: Inner::Blocking(io::BufWriter::new(io::stdout())),
        }
    }
}

impl Write for TerminalOutput {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match &mut self.inner {
            #[cfg(unix)]
            Inner::Bounded(bounded) => bounded.queue(buffer),
            Inner::Blocking(writer) => writer.write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.inner {
            #[cfg(unix)]
            Inner::Bounded(bounded) => bounded.drain_within(bounded.bound),
            Inner::Blocking(writer) => writer.flush(),
        }
    }
}

#[cfg(unix)]
#[derive(Debug)]
struct Bounded {
    file: std::fs::File,
    queued: Vec<u8>,
    bound: Duration,
}

#[cfg(unix)]
impl Bounded {
    fn queue(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if self.queued.len().saturating_add(buffer.len()) > MAX_QUEUED_BYTES {
            return Err(stalled("terminal output queue full"));
        }
        self.queued.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    /// Write the queue, waiting at most `bound` for the terminal to take it.
    /// A stall keeps the rest queued; any other failure discards it.
    fn drain_within(&mut self, bound: Duration) -> io::Result<()> {
        let deadline = tokio::time::Instant::now() + bound;
        let mut sent = 0;
        let result = loop {
            if sent == self.queued.len() {
                break Ok(());
            }
            match self.file.write(&self.queued[sent..]) {
                Ok(0) => break Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => sent += written,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if left.is_zero() {
                        break Err(stalled("terminal output stalled"));
                    }
                    // poll() cannot wait on a terminal on every Unix, so the
                    // wait is a short sleep, retried until the bound.
                    std::thread::sleep(left.min(RETRY_SLICE));
                }
                Err(error) => break Err(error),
            }
        };
        match &result {
            Err(error) if is_stalled_error(error) => {
                self.queued.drain(..sent);
            }
            _ => self.queued.clear(),
        }
        result
    }
}

#[cfg(unix)]
fn stalled(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, reason)
}

/// A non-blocking write handle of its own to stdout's terminal, or `None`
/// when stdout is not a terminal.
#[cfg(unix)]
fn terminal_device() -> Option<std::fs::File> {
    use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};

    let name = rustix::termios::ttyname(io::stdout(), Vec::new()).ok()?;
    std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(std::ffi::OsStr::from_bytes(name.as_bytes()))
        .ok()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Read;

    /// Both ends of a pipe, non-blocking, standing in for a terminal.
    fn pipe() -> io::Result<(std::fs::File, std::fs::File)> {
        let (reader, writer) = io::pipe()?;
        let ends = (
            std::os::fd::OwnedFd::from(reader),
            std::os::fd::OwnedFd::from(writer),
        );
        rustix::fs::fcntl_setfl(&ends.0, rustix::fs::OFlags::NONBLOCK)?;
        rustix::fs::fcntl_setfl(&ends.1, rustix::fs::OFlags::NONBLOCK)?;
        Ok((ends.0.into(), ends.1.into()))
    }

    fn read_available(reader: &mut std::fs::File, into: &mut Vec<u8>) -> io::Result<()> {
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => return Ok(()),
                Ok(read) => into.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    }

    #[test]
    fn a_full_terminal_bounds_the_flush_and_keeps_every_byte_in_order(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (mut reader, file) = pipe()?;
        let mut output = TerminalOutput {
            inner: Inner::Bounded(Bounded {
                file,
                queued: Vec::new(),
                bound: Duration::from_millis(20),
            }),
        };
        let payload: Vec<u8> = (0..256 * 1024).map(|at: u32| at.to_le_bytes()[0]).collect();
        output.write_all(&payload)?;
        let started = tokio::time::Instant::now();
        let flushed = output.flush();
        assert!(started.elapsed() < Duration::from_secs(1), "flush waited");
        assert!(flushed.is_err_and(|error| is_stalled_error(&error)));

        let mut received = Vec::new();
        loop {
            read_available(&mut reader, &mut received)?;
            match output.flush() {
                Ok(()) => break,
                Err(error) if !is_stalled_error(&error) => return Err(error.into()),
                Err(_) => {}
            }
        }
        read_available(&mut reader, &mut received)?;
        assert_eq!(received, payload);
        Ok(())
    }

    /// A terminal whose flush fails as told.
    struct Refusing(Option<io::ErrorKind>);

    impl Write for Refusing {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.0.map_or(Ok(()), |kind| Err(kind.into()))
        }
    }

    #[test]
    fn the_batch_notes_a_stall_until_a_flush_succeeds() -> Result<(), Box<dyn std::error::Error>> {
        let (bytes, batch) = (Cell::new(0), Batch::new(true));
        let mut output = Output::new(Refusing(Some(io::ErrorKind::WouldBlock)), &bytes, &batch);
        assert!(output.flush().is_err() && batch.stalled());
        {
            let _frame = batch.begin();
            output.inner.0 = None;
            output.flush()?;
            assert!(batch.stalled(), "a held flush cleared the stall");
        }
        output.inner.0 = Some(io::ErrorKind::BrokenPipe);
        assert!(
            output.flush().is_err() && !batch.stalled(),
            "a lost terminal read as stalled"
        );
        output.inner.0 = Some(io::ErrorKind::WouldBlock);
        assert!(output.flush().is_err() && batch.stalled());
        output.inner.0 = None;
        output.flush()?;
        assert!(!batch.stalled());
        Ok(())
    }

    #[test]
    fn a_queue_past_its_bound_refuses_more_without_writing(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (_reader, file) = pipe()?;
        let mut output = TerminalOutput {
            inner: Inner::Bounded(Bounded {
                file,
                queued: vec![0; MAX_QUEUED_BYTES],
                bound: Duration::ZERO,
            }),
        };
        assert!(output
            .write(b"x")
            .is_err_and(|error| is_stalled_error(&error)));
        Ok(())
    }
}
