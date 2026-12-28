//! The existing workspace path that a missing one can only have meant.

use std::path::{Component, Path};

use grapt_engine::call_repair::spelling::intended;

/// A directory with more entries is not searched for a near name.
const MAX_ENTRIES: usize = 4096;

/// A near path, relative to the workspace and written with `/`.
pub(super) struct NearPath {
    pub(super) path: String,
    /// The directory whose listing the correction came from.
    pub(super) parent: String,
}

/// The one path that `requested` misses by surrounding spaces, by separators
/// this host does not use, or by a single slip in one of its names. `None`
/// when `requested` exists, leaves the workspace, or could mean several.
pub(super) fn find(root: &Path, requested: &str) -> Option<NearPath> {
    if exists(root, requested) {
        return None;
    }
    let written = requested.trim().replace('\\', "/");
    if exists(root, &written) {
        return near(super::coding::workspace_relative(root, &written)?.to_str()?);
    }
    let relative = super::coding::workspace_relative(root, &written)?;
    let mut names: Vec<String> = Vec::new();
    let mut current = root.to_path_buf();
    let mut corrected = None;
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let name = match component {
            Component::Normal(name) => name.to_str()?,
            Component::CurDir => continue,
            _ => return None,
        };
        let last = components.peek().is_none();
        let name = if exists(&current, name) {
            name.to_owned()
        } else if corrected.is_none() {
            corrected = Some(names.join("/"));
            near_name(&current, name, last)?
        } else {
            return None;
        };
        current.push(&name);
        let metadata = std::fs::symlink_metadata(&current).ok()?;
        if grapt_tools::local::is_link(&metadata) || !last && !metadata.is_dir() {
            return None;
        }
        names.push(name);
    }
    let parent = corrected?;
    Some(NearPath {
        path: names.join("/"),
        parent: if parent.is_empty() {
            ".".to_owned()
        } else {
            parent
        },
    })
}

/// The file name of `requested` when it names nothing in the workspace, and is
/// plain enough to search for.
pub(super) fn missing_name<'a>(root: &Path, requested: &'a str) -> Option<&'a str> {
    let relative = super::coding::workspace_relative(root, requested)?;
    let name = relative.file_name()?.to_str()?;
    let plain = !name.contains(['*', '?', '[', ']', '{', '}', '!', '\\']);
    (plain && !exists(root, requested)).then_some(name)
}

fn near(relative: &str) -> Option<NearPath> {
    let path = relative.replace('\\', "/");
    let parent = match path.rsplit_once('/') {
        Some((parent, _)) => parent.to_owned(),
        None => ".".to_owned(),
    };
    Some(NearPath { path, parent })
}

fn exists(directory: &Path, name: &str) -> bool {
    !matches!(
        std::fs::symlink_metadata(directory.join(name)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

/// The one entry of `directory` that `wanted` is a slip for. An extension is
/// matched exactly: `main.c` and `main.h` are both what somebody meant.
fn near_name(directory: &Path, wanted: &str, any_kind: bool) -> Option<String> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(directory).ok()? {
        if entries.len() == MAX_ENTRIES {
            return None;
        }
        let entry = entry.ok()?;
        if let Ok(name) = entry.file_name().into_string() {
            let usable = any_kind || entry.file_type().is_ok_and(|kind| kind.is_dir());
            if usable && !grapt_tools::local::search::excluded(&name) {
                entries.push(name);
            }
        }
    }
    let (stem, extension) = parts(wanted);
    let near = entries.iter().filter_map(|name| {
        let (near_stem, near_extension) = parts(name);
        near_extension
            .eq_ignore_ascii_case(extension)
            .then_some((near_stem, name))
    });
    intended(stem, near).cloned()
}

fn parts(name: &str) -> (&str, &str) {
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, extension),
        _ => (name, ""),
    }
}
