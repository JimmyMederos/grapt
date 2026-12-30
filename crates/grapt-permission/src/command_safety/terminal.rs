//! What a terminal call runs, as its resolver settled it. The classifier reads
//! a resource as text anyone may have written; only here are the directory
//! and shell known to be paths, so only here is their prefix not a pattern.
use super::{classify, removes_files_in, Danger, ShellDialect};
use std::sync::Arc;

/// A terminal call's permission resource, built from its resolved directory
/// and shell, and the same text with those two paths as people write them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTerminal {
    resource: String,
    reading: String,
}

impl ResolvedTerminal {
    /// `workdir` and `shell` are the canonical paths the call will use, taken
    /// from its prepared target. `command` and `rest`, the lines after them,
    /// may hold anything: they are read exactly as written.
    pub fn new(command: &str, workdir: &str, shell: Option<&str>, rest: &str) -> Self {
        let text = |shown: fn(&str) -> String| {
            let shell = shell.map(|shell| format!("\nshell: {}", shown(shell)));
            format!(
                "{command}\nworkdir: {}{}\n{rest}",
                shown(workdir),
                shell.unwrap_or_default()
            )
        };
        Self {
            resource: text(str::to_owned),
            reading: text(plain),
        }
    }

    /// The text that is approved, shown and recorded.
    pub fn resource(&self) -> &str {
        &self.resource
    }

    /// What to read for `resource`: this call's own reading when it is this
    /// call's resource, and otherwise `resource` untouched.
    fn reading<'a>(&'a self, resource: &'a str) -> &'a str {
        if resource == self.resource {
            &self.reading
        } else {
            resource
        }
    }
}

/// How a shell command reaches its shell, from the prepared target and never
/// from the resource text.
#[derive(Debug, Clone, Default)]
pub struct ShellCall {
    /// The shell that reads the command; `None` where no known one does.
    pub dialect: Option<ShellDialect>,
    pub terminal: Option<Arc<ResolvedTerminal>>,
}

/// [`classify`] for a resource that may be `terminal`'s own.
pub fn classify_call(
    resource: &str,
    terminal: Option<&ResolvedTerminal>,
    workspace: Option<&str>,
) -> Option<Danger> {
    let reading = terminal.map_or(resource, |terminal| terminal.reading(resource));
    classify(reading, workspace)
}

/// [`removes_files_in`] for a resource that may be `call`'s own.
pub(crate) fn call_removes_files(resource: &str, call: Option<&ShellCall>) -> bool {
    let terminal = call.and_then(|call| call.terminal.as_deref());
    let reading = terminal.map_or(resource, |terminal| terminal.reading(resource));
    removes_files_in(reading, call.and_then(|call| call.dialect))
}

/// A resolved Windows path without the verbatim prefix resolving adds. A path
/// no resolver returns, one with a pattern or a `..` in it, is left as it is.
fn plain(path: &str) -> String {
    let settled = |rest: &str| {
        !rest.contains(['?', '*', '"', '<', '>', '|', '/'])
            && !rest.split('\\').any(|part| matches!(part, "." | ".."))
    };
    let rest = path.strip_prefix(r"\\?\").filter(|rest| settled(rest));
    match rest {
        Some(rest) => match (rest.as_bytes(), rest.strip_prefix(r"UNC\")) {
            (_, Some(share)) => format!(r"\\{share}"),
            ([letter, b':', b'\\', ..], None) if letter.is_ascii_alphabetic() => rest.to_owned(),
            _ => path.to_owned(),
        },
        None => path.to_owned(),
    }
}
