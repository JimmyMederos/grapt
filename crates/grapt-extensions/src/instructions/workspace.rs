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
        #[cfg(target_os = "linux")]
        match grapt_sandbox::Bwrap::target_entry(&path) {
            Ok(grapt_sandbox::TargetEntry::Present) => return "yes",
            Ok(grapt_sandbox::TargetEntry::Placeholder | grapt_sandbox::TargetEntry::Absent) => {}
            Err(_) => return "temporarily unavailable",
        }
        #[cfg(not(target_os = "linux"))]
        match std::fs::symlink_metadata(path) {
            Ok(_) => return "yes",
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return "temporarily unavailable",
        }
    }
    "no"
}

/// A context hook can remove execution tools after the journal is sampled.
/// Suppress just the notice in the outgoing system prefix in that case.
/// Never touch the pinned observation, historical updates or tool results.
pub fn withdraw_shell_notice(input: &mut [super::CodexInputItem]) {
    for item in input {
        let super::CodexInputItem::Message(message) = item else {
            break;
        };
        if message.role != super::MessageRole::System {
            break;
        }
        let text = &mut message.content;
        let facts = text
            .strip_prefix("Instruction source core/workspace:\n")
            .unwrap_or(text);
        if facts.starts_with("Git repository: ") && facts.ends_with(SHELL_NOTICE) {
            text.truncate(text.len() - SHELL_NOTICE.len());
            break;
        }
    }
}
