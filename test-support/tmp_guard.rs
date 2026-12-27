//! Drop-owned test scratch directories.
//!
//! A test that needs a filesystem scratch takes one of these instead of
//! naming a directory under the process temp by hand. `Dir::new` creates it
//! exclusively, so it never adopts a directory it did not make. The directory
//! is removed on drop, including on panic; it is kept only when
//! GRAPT_KEEP_TMP is set, for a developer inspecting a failure.
//! The base is std::env::temp_dir, so a harness can point tests off the
//! RAM-backed /tmp by setting TMPDIR.

#![allow(dead_code)]

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// The number the next directory takes in its name.
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// Owns the cleanup of the directory it names. `Dir(path)` takes over a path
/// something else creates.
#[derive(Debug)]
pub struct Dir(pub PathBuf);

impl Dir {
    /// Creates `grapt-<label>-<pid>-<n>` under the process temp directory.
    pub fn new(label: &str) -> io::Result<Dir> {
        Self::new_in(&std::env::temp_dir(), label)
    }

    /// Creates `grapt-<label>-<pid>-<n>` under `base`, passing over names a
    /// recycled process id left behind.
    pub fn new_in(base: &Path, label: &str) -> io::Result<Dir> {
        Self::new_from(base, label, &NEXT)
    }

    /// `new_in` numbered by the caller, so a test can stage a taken name.
    pub fn new_from(base: &Path, label: &str, next: &AtomicUsize) -> io::Result<Dir> {
        let pid = std::process::id();
        loop {
            let next = next.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("grapt-{label}-{pid}-{next}"));
            match std::fs::create_dir(&path) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                created => return created.map(|()| Dir(path)),
            }
        }
    }

    /// The same directory under its canonical name.
    pub fn canonical(mut self) -> io::Result<Dir> {
        self.0 = std::fs::canonicalize(&self.0)?;
        Ok(self)
    }
}

/// Whether dropped directories are kept for inspection.
pub fn kept() -> bool {
    std::env::var_os("GRAPT_KEEP_TMP").is_some()
}

impl std::ops::Deref for Dir {
    type Target = PathBuf;

    fn deref(&self) -> &PathBuf {
        &self.0
    }
}

impl<T: ?Sized> AsRef<T> for Dir
where
    PathBuf: AsRef<T>,
{
    fn as_ref(&self) -> &T {
        self.0.as_ref()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let path = self.0.display();
        if kept() {
            eprintln!("grapt test scratch kept for inspection: {path}");
        } else if let Err(error) = std::fs::remove_dir_all(&self.0) {
            if error.kind() != io::ErrorKind::NotFound {
                eprintln!("grapt test scratch cleanup failed: {path}: {error}");
            }
        }
    }
}
