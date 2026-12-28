//! Workspace facts sampled alongside ambient instructions, before journal I/O.
use super::{AmbientObservation, InstructionValue, SourceObservation};
use std::path::Path;

const SHELL_NOTICE: &str = "\nSandbox: Linux (bwrap); absent protected paths (such as AGENTS.md, AGENTS.override.md, CLAUDE.md, .grapt, .git) may appear as empty read-only directories during shell commands—check that a candidate is a regular file before reading it.";

impl AmbientObservation {
    pub fn workspace(&self, directory: &Path, sandboxed_shell: bool) -> String {
        let git = repository(directory);
        let instructions = match &self.source {
            SourceObservation::Available {
                value: InstructionValue::Text(text),
                ..
            } if !text.is_empty() => "loaded (managed by Grapt)",
            SourceObservation::Removed { .. } => "none (managed by Grapt)",
            _ => "temporarily unavailable",
        };
        let mut facts = format!(
            "Git repository: {git}\nRoot instructions: {instructions}\n\
             Grapt loads workspace and ancestor instructions automatically. Its file tools deliver nested instructions on initial text reads and edits. Shell commands do not."
        );
        if cfg!(target_os = "linux") && sandboxed_shell {
            facts.push_str(SHELL_NOTICE);
        }
        facts
    }
}

/// Like the sandbox, recognize both directories and linked-worktree pointers.
/// A failed or incomplete walk cannot establish absence. Never launch Git.
fn repository(directory: &Path) -> &'static str {
    for (depth, ancestor) in directory.ancestors().enumerate() {
        if depth == 64 {
            return "unknown (ancestor limit)";
        }
        let path = ancestor.join(".git");
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return "temporarily unavailable",
        };
        if metadata.is_dir() {
            #[cfg(target_os = "linux")]
            match grapt_sandbox::Bwrap::target_entry(&path) {
                Ok(grapt_sandbox::TargetEntry::Present) => {}
                Ok(
                    grapt_sandbox::TargetEntry::Placeholder | grapt_sandbox::TargetEntry::Absent,
                ) => continue,
                Err(_) => return "temporarily unavailable",
            }
            return "yes";
        }
        return if metadata.is_file() && git_pointer(&path).unwrap_or(false) {
            "yes"
        } else {
            "temporarily unavailable"
        };
    }
    "no"
}

/// Match the sandbox's bounded pointer read, including if the entry changes
/// between the metadata check and open. Never follow the pointer itself.
fn git_pointer(path: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW,
    );
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Ok(false);
    }
    let mut text = String::new();
    file.take(4097).read_to_string(&mut text)?;
    let line = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(&text);
    Ok(text.len() <= 4096
        && !line.contains(['\n', '\r', '\0'])
        && line
            .strip_prefix("gitdir: ")
            .is_some_and(|target| !target.trim().is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_worktrees_require_a_bounded_gitdir_line() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let git = dir.path().join(".git");
        for invalid in [
            "bogus",
            "gitdir:target",
            "gitdir:  ",
            "gitdir: target\nsecond",
            &format!("gitdir: {}", "x".repeat(4096)),
        ] {
            std::fs::write(&git, invalid)?;
            assert_eq!(repository(dir.path()), "temporarily unavailable");
        }
        std::fs::write(git, "gitdir: ../repo/.git/worktrees/sub\r\n")?;
        assert_eq!(repository(dir.path()), "yes");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn dangling_links_and_fifos_are_not_repositories() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let git = dir.path().join(".git");
        std::os::unix::fs::symlink("missing", &git)?;
        assert_eq!(repository(dir.path()), "temporarily unavailable");
        std::fs::remove_file(&git)?;
        nix::unistd::mkfifo(&git, nix::sys::stat::Mode::S_IRUSR)?;
        assert_eq!(repository(dir.path()), "temporarily unavailable");
        Ok(())
    }
}
