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
    /// The draft already ended in `\r`, so the newline written after it made
    /// a CRLF that belongs to the draft.
    carriage_return: bool,
}

impl DraftFile {
    /// Editors expect a file to end in a newline, so one is written after the
    /// draft and only that one is removed again on the way back.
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
                carriage_return: draft.ends_with('\r'),
            };
            let mut out = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&file.path)?;
            out.write_all(draft.as_bytes())?;
            out.write_all(b"\n")?;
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
        // Room for the draft and one CRLF, plus one byte that proves overflow.
        let ceiling = crate::MAX_DRAFT + 2;
        let mut bytes = Vec::new();
        file.take(ceiling as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(EditorError::Read)?;
        if bytes.len() > ceiling {
            return Err(EditorError::TooLarge);
        }
        let text = String::from_utf8(bytes).map_err(EditorError::NotText)?;
        let text = drop_written_newline(text, self.carriage_return);
        if text.len() > crate::MAX_DRAFT {
            return Err(EditorError::TooLarge);
        }
        Ok(text)
    }
}

impl Drop for DraftFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// Remove the line ending this file gained, keeping every one the draft had.
/// An editor that saves with CRLF endings turns the written `\n` into `\r\n`.
fn drop_written_newline(mut text: String, carriage_return: bool) -> String {
    if text.ends_with("\r\n") && !carriage_return {
        text.truncate(text.len() - 2);
    } else if text.ends_with('\n') {
        text.pop();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::{drop_written_newline, DraftFile};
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

    #[test]
    fn only_the_written_line_ending_is_removed() {
        assert_eq!(drop_written_newline("a\n".into(), false), "a");
        assert_eq!(drop_written_newline("a\n\n".into(), false), "a\n");
        assert_eq!(drop_written_newline("a\r\n".into(), false), "a");
        assert_eq!(drop_written_newline("a\r\n".into(), true), "a\r");
        assert_eq!(drop_written_newline("a".into(), false), "a");
        assert_eq!(drop_written_newline(String::new(), false), "");
    }
}
