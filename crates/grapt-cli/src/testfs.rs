//! Test-only filesystem helpers, shared by the crate's inline test modules.

use std::path::Path;

pub(crate) use crate::tmp_guard::Dir as ScratchDir;

/// Writes an executable to `path` (mode 0o700) without this process ever
/// holding the file open for write.
///
/// A test binary spawns children from many threads at once. A child forked
/// while this process holds a write descriptor on a file keeps a copy of it
/// in its own table until that child execs, and a spawn of that file inside
/// the interval fails with ETXTBSY ("Text file busy"): the descriptor's
/// O_CLOEXEC flag does not help, because the descriptor is still open in the
/// forked child before that exec. Writing through a short-lived child keeps
/// every descriptor of the file in that child's own table, which sibling
/// forks never sample. Same technique as `tests/public_seams.rs`.
#[cfg(unix)]
pub(crate) fn write_executable(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut writer = std::process::Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 700 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()?;
    writer
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("the stub writer has no stdin"))?
        .write_all(contents)?;
    let status = writer.wait()?;
    if !status.success() {
        return Err(std::io::Error::other(format!(
            "writing {path:?} failed: {status}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tmp_guard::kept;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn scratch_dir_never_deletes_preexisting_directory() -> std::io::Result<()> {
        let parent = ScratchDir::new("scratch-parent")?;
        let next = AtomicUsize::new(0);
        let preexisting = parent.join(format!("grapt-sentinel-{}-0", std::process::id()));
        std::fs::create_dir(&preexisting)?;
        let sentinel = preexisting.join("keep.txt");
        std::fs::write(&sentinel, b"untouched")?;

        let claimed = ScratchDir::new_from(&parent, "sentinel", &next)?;
        assert_eq!(
            next.load(Ordering::Relaxed),
            2,
            "the taken name was tried first"
        );
        assert_ne!(claimed.as_ref() as &Path, preexisting.as_path());
        assert_eq!(std::fs::read(&sentinel)?, b"untouched");
        let claimed_path = claimed.to_path_buf();
        drop(claimed);
        assert_eq!(claimed_path.exists(), kept());
        assert_eq!(std::fs::read(&sentinel)?, b"untouched");
        Ok(())
    }
}
