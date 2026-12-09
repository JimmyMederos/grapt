//! The draft's private copy for the editor, read back only as a bounded
//! regular file.
use crate::external_editor::EditorError;
use std::{
    fs::{DirBuilder, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

/// A private directory holding one draft file; dropping it removes both and
/// anything the editor left beside them, such as swap or backup files.
pub(super) struct DraftFile {
    directory: PathBuf,
    path: PathBuf,
}

impl DraftFile {
    /// The file holds the draft's exact bytes, and its exact bytes come back:
    /// whatever line endings the editor saves are the user's.
    pub(super) fn create(draft: &str) -> io::Result<Self> {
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
            let mut out = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&file.path)?;
            out.write_all(draft.as_bytes())?;
            return Ok(file);
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no unused private draft directory",
        ))
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Editors may replace the file rather than rewrite it, so it is opened
    /// by path only after the editor has ended. A FIFO, device or symlink put
    /// in its place is refused without blocking.
    pub(super) fn read(&self) -> Result<String, EditorError> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(&self.path)
            .map_err(EditorError::Read)?;
        if !file.metadata().map_err(EditorError::Read)?.is_file() {
            return Err(EditorError::NotRegular);
        }
        // One byte past the limit proves overflow without reading further.
        let mut bytes = Vec::new();
        file.take(crate::MAX_DRAFT as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(EditorError::Read)?;
        if bytes.len() > crate::MAX_DRAFT {
            return Err(EditorError::TooLarge);
        }
        String::from_utf8(bytes).map_err(EditorError::NotText)
    }
}

impl Drop for DraftFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

#[cfg(test)]
mod tests {
    use super::DraftFile;
    use crate::external_editor::EditorError;

    #[test]
    fn a_fifo_in_place_of_the_draft_is_refused_and_removed() -> crate::test_support::Result {
        let draft = DraftFile::create("text")?;
        std::fs::remove_file(draft.path())?;
        let made = std::process::Command::new("mkfifo")
            .arg(draft.path())
            .status()?;
        assert!(made.success());
        assert!(matches!(draft.read(), Err(EditorError::NotRegular)));
        let directory = draft.directory.clone();
        drop(draft);
        assert!(!directory.exists());
        Ok(())
    }
}
