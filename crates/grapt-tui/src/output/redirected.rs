//! Serialize redirected frames, notices and cleanup on one writer. A pipe
//! may block forever, so the UI waits only for a bounded acknowledgement.
//! Never hold the process stdout lock or change flags shared with the caller.
use super::{stalled, RETRY_SLICE};
use std::{
    cell::RefCell,
    fs::File,
    io::{self, Write},
    os::fd::AsFd,
    sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    time::Duration,
};
use tokio::time::Instant;

thread_local! {
    static WRITER: io::Result<RefCell<Writer>> = io::stdout().as_fd().try_clone_to_owned()
        .and_then(|fd| Writer::start(fd.into())).map(RefCell::new);
}

pub(super) fn flush(queue: &mut Vec<u8>, bound: Duration) -> io::Result<()> {
    WRITER.with(|writer| match writer {
        Ok(writer) => writer.borrow_mut().flush(queue, bound),
        Err(error) => Err(io::Error::new(error.kind(), error.to_string())),
    })
}

struct Writer {
    send: SyncSender<Vec<u8>>,
    done: Receiver<io::Result<()>>,
    pending: bool,
}

impl Writer {
    fn start(mut file: File) -> io::Result<Self> {
        let (send, input) = mpsc::sync_channel::<Vec<u8>>(1);
        let (reply, done) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("tui-r-output".into())
            .spawn(move || {
                while let Ok(bytes) = input.recv() {
                    if reply.send(write_batch(&mut file, &bytes)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            send,
            done,
            pending: false,
        })
    }

    fn flush(&mut self, queue: &mut Vec<u8>, bound: Duration) -> io::Result<()> {
        let deadline = Instant::now() + bound;
        loop {
            // At most one batch is in flight. A timeout leaves its receipt
            // outstanding, so another flush never resends a partial write.
            if self.pending {
                let left = deadline.saturating_duration_since(Instant::now());
                let result = self.done.recv_timeout(left).map_err(|error| match error {
                    RecvTimeoutError::Timeout => stalled("redirected output stalled"),
                    RecvTimeoutError::Disconnected => io::ErrorKind::BrokenPipe.into(),
                })?;
                self.pending = false;
                result?;
            }
            if queue.is_empty() {
                return Ok(());
            }
            self.send
                .try_send(std::mem::take(queue))
                .map_err(|_| io::ErrorKind::BrokenPipe)?;
            self.pending = true;
        }
    }
}

fn write_batch(file: &mut File, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        match file.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(sent) => bytes = &bytes[sent..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(RETRY_SLICE)
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read, os::fd::OwnedFd};

    #[test]
    fn stalled_recorder_resumes_in_order_without_repeating_partial_writes(
    ) -> crate::test_support::Result {
        let (mut reader, pipe) = io::pipe()?;
        let mut writer = Writer::start(OwnedFd::from(pipe).into())?;
        let payload = vec![b'x'; 2 * 1024 * 1024];
        let mut queue = payload.clone();
        let start = Instant::now();
        assert!(writer
            .flush(&mut queue, Duration::from_millis(20))
            .is_err_and(|e| crate::output::is_stalled_error(&e)));
        assert!(start.elapsed() < Duration::from_secs(1));
        queue.extend_from_slice(b"end");
        assert!(writer
            .flush(&mut queue, Duration::ZERO)
            .is_err_and(|e| crate::output::is_stalled_error(&e)));
        assert_eq!(queue, b"end");
        let drain = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).map(|_| bytes)
        });
        writer.flush(&mut queue, Duration::from_secs(5))?;
        drop(writer);
        let bytes = drain.join().map_err(|_| "recorder stopped")??;
        assert_eq!(bytes.strip_suffix(b"end"), Some(payload.as_slice()));
        Ok(())
    }

    #[test]
    fn closed_recorder_reports_a_broken_pipe() -> crate::test_support::Result {
        let (reader, pipe) = io::pipe()?;
        drop(reader);
        let mut writer = Writer::start(OwnedFd::from(pipe).into())?;
        let result = writer.flush(&mut vec![1], Duration::from_secs(1));
        assert!(result.is_err_and(|e| e.kind() == io::ErrorKind::BrokenPipe));
        Ok(())
    }
}
