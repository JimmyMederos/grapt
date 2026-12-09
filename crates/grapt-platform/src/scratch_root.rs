//! One owned scratch root shared by this crate's in-source tests.
use std::sync::atomic::{AtomicU32, Ordering};

/// A scratch directory claimed by `create_dir` alone: the claim fails when
/// the path already exists, so nothing an earlier run or process left behind
/// can be mistaken for this test's, and dropping the guard removes only the
/// bytes this test created.
pub(crate) struct ScratchRoot(std::path::PathBuf);

impl ScratchRoot {
    pub(crate) fn new(label: &str) -> std::io::Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        for _ in 0..64 {
            let path = std::env::temp_dir().join(format!(
                "grapt-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "scratch root could not be claimed",
        ))
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for ScratchRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
