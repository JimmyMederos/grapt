//! Where this process's log records go: stderr, or one file installed before
//! any record is written. The choice is made once, by the install or by the
//! first record, so no writer ever moves from one output to another. Each
//! record lands whole under one lock, so writers never splice into each other.
use std::fs::File;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

pub(crate) enum Destination {
    Stderr,
    File(Records),
}

static DESTINATION: OnceLock<Destination> = OnceLock::new();

/// The destination, choosing stderr if nothing was installed.
pub(crate) fn chosen() -> &'static Destination {
    DESTINATION.get_or_init(|| Destination::Stderr)
}

/// Send every later record from every writer to `file` instead of stderr.
/// Refused, with nothing changed, once any record is written or a process log
/// writer is opened.
pub fn install_file(file: File) -> io::Result<()> {
    DESTINATION
        .set(Destination::File(Records(Arc::new(Mutex::new(file)))))
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "this process's log already has its destination; install the file before opening a process log writer or writing a record",
            )
        })
}

/// Whether an installed file already receives this process's records. Asking
/// chooses nothing: a process that has written no record can still install.
pub fn file_installed() -> bool {
    matches!(DESTINATION.get(), Some(Destination::File(_)))
}

/// Write one complete, newline-terminated record, synchronously.
pub fn write_record(record: &[u8]) -> io::Result<()> {
    match chosen() {
        Destination::Stderr => io::stderr().lock().write_all(record),
        Destination::File(records) => records.write_whole(record),
    }
}

/// The installed file, shared by every writer.
#[derive(Clone)]
pub(crate) struct Records(Arc<Mutex<File>>);

impl Records {
    fn write_whole(&self, record: &[u8]) -> io::Result<()> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write_all(record)
    }
}

/// Each write lands whole, so a caller's single buffer stays one record.
impl Write for Records {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.write_whole(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
