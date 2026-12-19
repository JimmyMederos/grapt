//! One identity for the workspace a directory names, for listing by it.
//!
//! A Session records its directory as it was placed: canonical outside a Git
//! repository, the spelling it was asked for inside one, and as its own
//! platform spelled it. A list filter names a workspace by any spelling. The
//! filter and every stored directory are read through [`identity`], so all
//! spellings of one directory meet and two distinct directories never do.

use std::path::Path;

use grapt_types::{LocationRef, Platform};

/// The most distinct stored directories one list request resolves and keeps.
pub(super) const MAX_RESOLVED: usize = 1_024;

/// The identity of the workspace `directory` names; `None` when it names no
/// location.
///
/// A directory that resolves on this machine is named by its canonical path:
/// a trailing separator, a `.` or `..` component and a symbolic link name the
/// one it reaches, and on Windows so do either separator, the verbatim
/// `\\?\` form and any letter case. One that no longer resolves (removed
/// since, or recorded on another platform) is named by its own spelling,
/// read lexically under the same rules, so its Sessions stay listable by the
/// directory they recorded. A POSIX backslash is a name byte, never a
/// separator.
///
/// The platform is read from the spelling, as [`LocationRef::durable`] reads
/// it, except that on a POSIX host a `/`-prefixed spelling that resolves on
/// disk (including `//tmp/...`) is always a POSIX directory, while a
/// non-existent `//server/share` spelling keeps Windows UNC normalization so
/// cross-platform records remain distinct. Three or more leading separators
/// name the POSIX root, as one does.
pub(super) fn identity(directory: &str) -> Option<String> {
    if Platform::host() == Platform::Posix && directory.starts_with('/') {
        let _ = LocationRef::on(Platform::Posix, directory, None).ok()?;
        if let Some(resolved) = std::fs::canonicalize(Path::new(directory))
            .ok()
            .and_then(|path| path.to_str().map(str::to_owned))
            .and_then(|path| LocationRef::on(Platform::Posix, &path, None).ok())
        {
            return Some(format!("/{}", components(resolved.directory()).join("/")));
        }
    }
    let unc = directory
        .strip_prefix("//")
        .is_some_and(|rest| !rest.is_empty() && !rest.starts_with('/'));
    let platform = if directory.starts_with('/') && !unc {
        Platform::Posix
    } else {
        Platform::Windows
    };
    identity_on(platform, directory)
}

/// The workspace identity of `directory` under its known `platform`, so a
/// Windows UNC filter normalized to `//server/share` never collides with an
/// existing POSIX path of the same suffix on a POSIX host.
pub(super) fn location_identity(location: &LocationRef) -> Option<String> {
    identity_on(location.platform(), location.directory())
}

fn identity_on(platform: Platform, directory: &str) -> Option<String> {
    let placed = LocationRef::on(platform, directory, None).ok()?;
    let resolved = (platform == Platform::host())
        .then(|| std::fs::canonicalize(Path::new(directory)).ok())
        .flatten()
        .and_then(|path| path.to_str().map(str::to_owned))
        .and_then(|path| LocationRef::on(platform, &path, None).ok());
    let directory = resolved.as_ref().unwrap_or(&placed).directory();
    Some(match platform {
        Platform::Posix => format!("/{}", components(directory).join("/")),
        Platform::Windows => windows(directory),
    })
}

/// A Windows directory, already `/`-separated: its root (a drive, or a UNC
/// server and share) without the verbatim prefix, then its components, in
/// one letter case.
fn windows(directory: &str) -> String {
    // Windows reads the verbatim `UNC` in any letter case.
    let plain = match directory.strip_prefix("//?/") {
        Some(verbatim) => match verbatim.get(..4).zip(verbatim.get(4..)) {
            Some((unc, share)) if unc.eq_ignore_ascii_case("UNC/") => format!("//{share}"),
            _ => verbatim.to_owned(),
        },
        None => directory.to_owned(),
    };
    let (root, rest) = match plain.strip_prefix("//") {
        Some(unc) => {
            let mut parts = unc.splitn(3, '/');
            let (server, share) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            (format!("//{server}/{share}"), parts.next().unwrap_or(""))
        }
        None => plain
            .split_once('/')
            .map_or((plain.clone(), ""), |(drive, rest)| {
                (drive.to_owned(), rest)
            }),
    };
    format!("{root}/{}", components(rest).join("/")).to_lowercase()
}

/// `path`'s named components, `/`-separated, with empty and `.` components
/// dropped and each `..` taking back the one before it.
fn components(path: &str) -> Vec<&str> {
    let mut kept = Vec::new();
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                kept.pop();
            }
            name => kept.push(name),
        }
    }
    kept
}
