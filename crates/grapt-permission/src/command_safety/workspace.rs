//! Workspace-boundary path checks and normalization.
use super::{Analyzer, Word};

impl Analyzer {
    pub(super) fn outside_word(&self, word: &Word) -> bool {
        word.dynamic || self.outside(&word.text)
    }

    /// Whether writing `path` could reach past the workspace.
    pub(super) fn outside(&self, path: &str) -> bool {
        let path = path.trim();
        let lower = path.to_ascii_lowercase();
        if path.is_empty()
            || matches!(
                lower.as_str(),
                "-" | "/dev/null"
                    | "/dev/stdout"
                    | "/dev/stderr"
                    | "/dev/tty"
                    | "nul"
                    | "nul:"
                    | "$null"
                    | "con"
            )
            || lower.starts_with("/dev/fd/")
        {
            return false;
        }
        let relative = ["$pwd", "${pwd}"].iter().find_map(|prefix| {
            lower
                .strip_prefix(prefix)
                .filter(|rest| rest.is_empty() || rest.starts_with(['/', '\\']))
                .map(|rest| rest.trim_start_matches(['/', '\\']))
        });
        if let Some(rest) = relative {
            return self.outside_cwd || escapes(rest);
        }
        if path.starts_with(['~', '$', '%']) {
            return true;
        }
        if is_absolute(path) {
            let target = normalize(path);
            return !self.workspace.as_ref().is_some_and(|root| {
                target == *root
                    || target
                        .strip_prefix(root.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            });
        }
        self.outside_cwd || escapes(path)
    }
}

fn is_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with(['/', '\\'])
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
}

/// A verbatim drive or share path without its `\\?\` prefix; any other text
/// as it is. What follows the prefix is kept, so it is still read.
pub(super) fn without_verbatim_prefix(path: &str) -> &str {
    let Some(rest) = path.strip_prefix(r"\\?\") else {
        return path;
    };
    let drive =
        matches!(rest.as_bytes(), [letter, b':', b'\\', ..] if letter.is_ascii_alphabetic());
    if drive || rest.starts_with(r"UNC\") {
        rest
    } else {
        path
    }
}

/// A relative path whose `..` segments climb above its starting directory.
fn escapes(path: &str) -> bool {
    let mut depth: usize = 0;
    for segment in path.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." => match depth.checked_sub(1) {
                Some(up) => depth = up,
                None => return true,
            },
            _ => depth += 1,
        }
    }
    false
}

/// Forward slashes, no `.`/`..`/empty segments, and a lowercase drive path,
/// so a workspace and a target compare as text.
pub(super) fn normalize(path: &str) -> String {
    let windows = cfg!(windows) || path.starts_with(r"\\") || path.as_bytes().get(1) == Some(&b':');
    let path = path.replace('\\', "/");
    let path = if windows {
        grapt_types::path::windows_comparison_key(&path)
    } else {
        path
    };
    let drive = path.as_bytes().get(1) == Some(&b':');
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            _ => segments.push(segment),
        }
    }
    let joined = segments.join("/");
    if drive {
        joined.to_ascii_lowercase()
    } else {
        format!("/{joined}")
    }
}
