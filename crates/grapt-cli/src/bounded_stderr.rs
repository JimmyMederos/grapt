//! Report a final diagnostic line to stderr without letting a stalled terminal
//! or full pipe hold process exit open.
use std::io::{self, Write};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

/// How long an interactive shutdown waits for stderr to accept a final line.
pub(crate) const EXIT_NOTICE_BOUND: Duration = Duration::from_millis(100);

/// Write `line` followed by a newline to stderr, waiting at most `wait`.
/// Losing a final notice is better than hanging process exit on a terminal
/// whose reader stopped draining.
pub(crate) async fn write_line_within(line: String, wait: Duration) {
    let Some(sink) = stderr_sink() else {
        return;
    };
    write_line_to_within(sink, line, wait).await;
}

/// Blocking counterpart for post-runtime teardown paths that cannot hold
/// process exit open on a stalled terminal or pipe.
pub(crate) fn write_line_blocking_within(line: String, wait: Duration) {
    let Some(sink) = stderr_sink() else {
        return;
    };
    write_line_to_blocking_within(sink, line, wait);
}

pub(crate) async fn write_line_to_within<W: Write + Send + 'static>(
    mut sink: W,
    mut line: String,
    wait: Duration,
) {
    line.push('\n');
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    // Detached OS thread: never enters Tokio's blocking pool, so a permanently
    // blocked terminal or pipe cannot stall runtime drop or process exit.
    let spawned = std::thread::Builder::new()
        .name("grapt-stderr".into())
        .spawn(move || {
            let _ = sink.write_all(line.as_bytes());
            let _ = sink.flush();
            let _ = done_tx.send(());
        });
    if spawned.is_ok() {
        let _ = tokio::time::timeout(wait, done_rx).await;
    }
}

pub(crate) fn write_line_to_blocking_within<W: Write + Send + 'static>(
    mut sink: W,
    mut line: String,
    wait: Duration,
) {
    line.push('\n');
    let caller = std::thread::current();
    let done = Arc::new(AtomicBool::new(false));
    let worker_done = Arc::clone(&done);
    let spawned = std::thread::Builder::new()
        .name("grapt-stderr".into())
        .spawn(move || {
            let _ = sink.write_all(line.as_bytes());
            let _ = sink.flush();
            worker_done.store(true, Ordering::Release);
            caller.unpark();
        });
    if spawned.is_ok() {
        let deadline = tokio::time::Instant::now() + wait;
        while !done.load(Ordering::Acquire) {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            std::thread::park_timeout(remaining);
        }
    }
}

enum StderrSink {
    File(std::fs::File),
    #[cfg(windows)]
    Console,
}

impl Write for StderrSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::File(file) => file.write(buf),
            #[cfg(windows)]
            Self::Console => io::stderr().write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::File(file) => file.flush(),
            #[cfg(windows)]
            Self::Console => io::stderr().flush(),
        }
    }
}

fn stderr_sink() -> Option<StderrSink> {
    #[cfg(windows)]
    {
        use std::io::IsTerminal;
        if io::stderr().is_terminal() {
            // Preserve Rust's Windows console UTF-16 (`WriteConsoleW`) path for
            // interactive consoles so non-ASCII paths and notices stay intact.
            return Some(StderrSink::Console);
        }
    }
    stderr_file().ok().map(StderrSink::File)
}

/// Duplicate the OS stderr handle so a stalled write never holds Rust's global
/// stderr lock against unrelated diagnostics.
pub(crate) fn stderr_file() -> io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        Ok(std::fs::File::from(
            io::stderr().as_fd().try_clone_to_owned()?,
        ))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        Ok(std::fs::File::from(
            io::stderr().as_handle().try_clone_to_owned()?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct DelayedSink {
        delay: Duration,
        written: Arc<Mutex<Vec<u8>>>,
        completed: Arc<AtomicBool>,
    }

    impl Write for DelayedSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            std::thread::sleep(self.delay);
            if let Ok(mut guard) = self.written.lock() {
                guard.extend_from_slice(buf);
            }
            self.completed.store(true, Ordering::Release);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn waits_for_complete_line_before_returning_when_writer_is_healthy(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let written = Arc::new(Mutex::new(Vec::new()));
        let completed = Arc::new(AtomicBool::new(false));
        let sink = DelayedSink {
            delay: Duration::from_millis(20),
            written: Arc::clone(&written),
            completed: Arc::clone(&completed),
        };
        write_line_to_within(
            sink,
            "grapt: stateengine notice".to_owned(),
            Duration::from_secs(1),
        )
        .await;
        assert!(
            completed.load(Ordering::Acquire),
            "helper returned before healthy writer completed"
        );
        let bytes = written
            .lock()
            .map_err(|_| "recording mutex poisoned")?
            .clone();
        assert_eq!(bytes, b"grapt: stateengine notice\n");
        Ok(())
    }

    #[test]
    fn blocking_helper_waits_for_healthy_writer_before_returning(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let written = Arc::new(Mutex::new(Vec::new()));
        let completed = Arc::new(AtomicBool::new(false));
        let sink = DelayedSink {
            delay: Duration::from_millis(20),
            written: Arc::clone(&written),
            completed: Arc::clone(&completed),
        };
        write_line_to_blocking_within(
            sink,
            "grapt: drain failure".to_owned(),
            Duration::from_secs(1),
        );
        assert!(
            completed.load(Ordering::Acquire),
            "blocking helper returned before healthy writer completed"
        );
        let bytes = written
            .lock()
            .map_err(|_| "recording mutex poisoned")?
            .clone();
        assert_eq!(bytes, b"grapt: drain failure\n");
        Ok(())
    }

    struct BlockedSink {
        entered: Option<tokio::sync::oneshot::Sender<()>>,
        release: Option<tokio::sync::oneshot::Receiver<()>>,
    }

    impl Write for BlockedSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if let Some(entered) = self.entered.take() {
                let _ = entered.send(());
            }
            if let Some(release) = self.release.take() {
                let _ = release.blocking_recv();
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn returns_within_bound_when_stderr_writer_blocks(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let sink = BlockedSink {
            entered: Some(entered_tx),
            release: Some(release_rx),
        };
        let started = tokio::time::Instant::now();
        write_line_to_within(
            sink,
            "grapt: blocked notice".to_owned(),
            Duration::from_millis(50),
        )
        .await;
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "blocked stderr write held exit for {elapsed:?}"
        );
        tokio::time::timeout(Duration::from_secs(1), entered_rx).await??;
        drop(release_tx);
        Ok(())
    }

    #[test]
    fn blocking_helper_returns_within_bound_when_stderr_writer_blocks(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let sink = BlockedSink {
            entered: Some(entered_tx),
            release: Some(release_rx),
        };
        let started = tokio::time::Instant::now();
        write_line_to_blocking_within(
            sink,
            "grapt: blocked notice".to_owned(),
            Duration::from_millis(50),
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "blocked stderr write held exit for {elapsed:?}"
        );
        entered_rx.blocking_recv()?;
        drop(release_tx);
        Ok(())
    }
}
