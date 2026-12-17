//! Platform-appropriate readiness waiting for `/dev/tty`.
//!
//! Linux/Android `epoll` monitors `/dev/tty` directly via Tokio's `AsyncFd`.
//! macOS/BSD `kqueue` (and `poll(2)` on macOS) reject `/dev/tty` with `EINVAL` /
//! `POLLNVAL`, so non-Linux Unix uses a dedicated `select(2)` readiness thread
//! that never reads from `/dev/tty` and only wakes the async task when bytes are
//! ready to read.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;

pub(super) struct TtySource {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    inner: tokio::io::unix::AsyncFd<File>,
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    inner: SelectSource,
}

impl TtySource {
    pub(super) fn open() -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/tty")?;
        Self::from_file(file)
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn from_file(file: File) -> io::Result<Self> {
        // Tokio's replacement registration API is unsafe. This safe constructor
        // owns a private File: its descriptor stays open and unchanged, is never
        // duplicated, and is only borrowed below for read, satisfying
        // registration's I/O-safety requirements without exposing an arbitrary
        // AsRawFd wrapper.
        #[expect(
            deprecated,
            reason = "private owned File satisfies AsyncFd registration's I/O-safety requirements"
        )]
        let inner = tokio::io::unix::AsyncFd::with_interest(file, tokio::io::Interest::READABLE)?;
        Ok(Self { inner })
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn from_file(file: File) -> io::Result<Self> {
        Ok(Self {
            inner: SelectSource::new(file)?,
        })
    }

    /// Cancel-safe async read from the non-blocking `/dev/tty` handle.
    pub(super) async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            loop {
                let mut ready = self.inner.readable().await?;
                match ready.try_io(|inner| {
                    let mut file = inner.get_ref();
                    file.read(buf)
                }) {
                    Ok(result) => return result,
                    Err(_would_block) => continue,
                }
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            self.inner.read(buf).await
        }
    }

    /// Discard any stale readiness notification raised while a child editor held `/dev/tty`,
    /// preserving any OS error reported by the readiness waiter.
    pub(super) fn after_hold(&mut self) -> io::Result<()> {
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        return self.inner.after_hold();
        #[cfg(any(target_os = "linux", target_os = "android"))]
        Ok(())
    }
}

/// Safe `select(2)`-backed readiness waiter for Unix platforms whose `kqueue`
/// rejects `/dev/tty` with `EINVAL` (notably macOS/Darwin).
///
/// The helper thread NEVER calls `read(2)` on the TTY descriptor: it waits for
/// a 1-byte arm token on `arm_rx`, blocks in `select(2)` on `{tty_watch, stop_rx}`,
/// notifies `ready_tx`, and returns to waiting on `arm_rx`. While an external
/// editor holds the terminal, no arm token is sent so the helper remains parked.
#[cfg(any(test, not(any(target_os = "linux", target_os = "android"))))]
struct SelectSource {
    file: File,
    arm_tx: std::io::PipeWriter,
    _stop_tx: std::io::PipeWriter,
    ready_rx: tokio::sync::mpsc::Receiver<io::Result<()>>,
    armed: bool,
}

#[cfg(any(test, not(any(target_os = "linux", target_os = "android"))))]
impl SelectSource {
    fn new(file: File) -> io::Result<Self> {
        use std::os::fd::AsRawFd;

        let tty_watch = file.try_clone()?;
        let (arm_rx, arm_tx) = std::io::pipe()?;
        let (stop_rx, stop_tx) = std::io::pipe()?;
        for fd in [tty_watch.as_raw_fd(), stop_rx.as_raw_fd()] {
            if !usize::try_from(fd).is_ok_and(|raw| raw < nix::sys::select::FD_SETSIZE) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "tty descriptor exceeds FD_SETSIZE",
                ));
            }
        }
        let (ready_tx, ready_rx) = tokio::sync::mpsc::channel(1);
        std::thread::Builder::new()
            .name("tui-r-tty-wait".into())
            .spawn(move || select_loop(tty_watch, arm_rx, stop_rx, ready_tx))?;
        Ok(Self {
            file,
            arm_tx,
            _stop_tx: stop_tx,
            ready_rx,
            armed: false,
        })
    }

    async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use std::io::Write;
        loop {
            if !self.armed {
                self.arm_tx.write_all(&[1])?;
                self.armed = true;
            }
            match self.ready_rx.recv().await {
                Some(Ok(())) => {
                    self.armed = false;
                    match self.file.read(buf) {
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                        other => return other,
                    }
                }
                Some(Err(error)) => {
                    self.armed = false;
                    return Err(error);
                }
                None => {
                    self.armed = false;
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "tty readiness waiter stopped",
                    ));
                }
            }
        }
    }

    fn after_hold(&mut self) -> io::Result<()> {
        match self.ready_rx.try_recv() {
            Ok(Ok(())) => {
                self.armed = false;
                Ok(())
            }
            Ok(Err(error)) => {
                self.armed = false;
                Err(error)
            }
            Err(_) => Ok(()),
        }
    }
}

#[cfg(any(test, not(any(target_os = "linux", target_os = "android"))))]
fn select_loop(
    tty_watch: File,
    mut arm_rx: std::io::PipeReader,
    stop_rx: std::io::PipeReader,
    ready_tx: tokio::sync::mpsc::Sender<io::Result<()>>,
) {
    use nix::errno::Errno;
    use nix::sys::select::{select, FdSet};
    use std::os::fd::AsFd;

    let mut token = [0u8; 1];
    loop {
        match arm_rx.read(&mut token) {
            Ok(0) => return,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
        loop {
            let mut read_fds = FdSet::new();
            read_fds.insert(tty_watch.as_fd());
            read_fds.insert(stop_rx.as_fd());
            match select(None, &mut read_fds, None, None, None) {
                Ok(_) => {
                    if read_fds.contains(stop_rx.as_fd()) {
                        return;
                    }
                    if read_fds.contains(tty_watch.as_fd()) {
                        if ready_tx.blocking_send(Ok(())).is_err() {
                            return;
                        }
                        break;
                    }
                }
                Err(Errno::EINTR) => continue,
                Err(errno) => {
                    let _ = ready_tx.blocking_send(Err(io::Error::from_raw_os_error(errno as i32)));
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SelectSource;
    use std::fs::File;
    use std::io::Write;
    use std::os::fd::OwnedFd;
    use std::time::Duration;

    fn nonblocking_pipe() -> Result<(File, std::io::PipeWriter), Box<dyn std::error::Error>> {
        let (reader, writer) = std::io::pipe()?;
        let fd: OwnedFd = reader.into();
        let flags = rustix::fs::fcntl_getfl(&fd)?;
        rustix::fs::fcntl_setfl(&fd, flags | rustix::fs::OFlags::NONBLOCK)?;
        Ok((File::from(fd), writer))
    }

    #[tokio::test]
    async fn select_source_reads_is_cancel_safe_and_handles_hold(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (reader, mut writer) = nonblocking_pipe()?;
        let mut source = SelectSource::new(reader)?;
        let mut buf = [0u8; 64];

        // Cancel a pending read via timeout (simulating tokio::select! picking a timer),
        // then write bytes and confirm the subsequent read receives every byte intact.
        let timed_out =
            tokio::time::timeout(Duration::from_millis(20), source.read(&mut buf)).await;
        assert!(
            timed_out.is_err(),
            "idle select source must wait without spinning"
        );

        writer.write_all(b"hello")?;
        let n = tokio::time::timeout(Duration::from_secs(1), source.read(&mut buf)).await??;
        assert_eq!(&buf[..n], b"hello");

        // Simulate hold/resume clearing a stale notification and continuing cleanly.
        source.after_hold()?;
        writer.write_all(b"world")?;
        let n = tokio::time::timeout(Duration::from_secs(1), source.read(&mut buf)).await??;
        assert_eq!(&buf[..n], b"world");

        // EOF surfaces as Ok(0).
        drop(writer);
        let n = tokio::time::timeout(Duration::from_secs(1), source.read(&mut buf)).await??;
        assert_eq!(n, 0);
        Ok(())
    }
}
