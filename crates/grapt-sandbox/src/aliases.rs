//! Reject protected inode aliases before installing path-based containment.
//!
//! A read-only bind covers names, so another link to a protected inode could
//! still change it. A multi-link file is accepted only when every one of its
//! links lies inside the protected trees, as with a build tool's uplifted
//! binary and its hashed twin in one protected directory.
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::SandboxError;

/// One directory entry by physical identity: its parent directory's device
/// and inode and the entry's stored name. Bind mounts, linked parents and
/// repeated roots all reach the same key.
type Entry = (u64, u64, OsString);

/// The links seen inside the protected trees for one multi-link inode.
struct Links {
    count: u64,
    seen: BTreeSet<Entry>,
    first: PathBuf,
}

type Linked = BTreeMap<(u64, u64), Links>;

pub(super) fn check(
    paths: &[PathBuf],
    writable: &[PathBuf],
    helper: Option<&Path>,
) -> Result<(), SandboxError> {
    check_links(paths, writable, helper, false)
}

/// A symlink beneath a denied tree is hidden with its containing directory.
/// Only inode aliases of files stored in that tree can expose their contents.
pub(super) fn check_denied(paths: &[PathBuf]) -> Result<(), SandboxError> {
    check_links(paths, &[], None, true)
}

fn check_links(
    paths: &[PathBuf],
    writable: &[PathBuf],
    helper: Option<&Path>,
    denied: bool,
) -> Result<(), SandboxError> {
    let mut pending = paths
        .iter()
        .map(|path| (path.clone(), 0))
        .collect::<Vec<_>>();
    let mut linked = Linked::new();
    let mut remaining = 65_536_usize;
    while let Some((path, depth)) = pending.pop() {
        remaining = remaining.checked_sub(1).ok_or_else(|| {
            SandboxError::Invalid("sandbox protected tree exceeds 65536 entries".into())
        })?;
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(SandboxError::Invalid(format!(
                    "sandbox protected metadata unavailable at {}: {error}",
                    path.display()
                )));
            }
        };
        if metadata.is_file() && metadata.nlink() != 1 {
            record(&mut linked, &metadata, &path)?;
        }
        if metadata.is_symlink() && !denied {
            let target = match fs::canonicalize(&path) {
                Ok(target) => target,
                Err(error)
                    if depth == 1
                        && error.kind() == std::io::ErrorKind::NotFound
                        && helper.is_some_and(|helper| {
                            missing_install_sibling(&path, helper, paths, writable)
                        }) =>
                {
                    continue
                }
                Err(error) => {
                    return Err(SandboxError::Invalid(format!(
                        "sandbox protected link unavailable at {}: {error}",
                        path.display()
                    )));
                }
            };
            let target_metadata = fs::metadata(&target).map_err(|error| {
                SandboxError::Invalid(format!(
                    "sandbox protected link target unavailable at {}: {error}",
                    path.display()
                ))
            })?;
            if target_metadata.is_dir() || writable.iter().any(|root| target.starts_with(root)) {
                return Err(SandboxError::Invalid(format!(
                    "sandbox protected link exposes a mutable or unbounded target: {}",
                    path.display()
                )));
            }
            // A target link only counts once the walk reaches it under its own name.
            if target_metadata.is_file() && target_metadata.nlink() != 1 {
                links(&mut linked, &target_metadata, &path)?;
            }
        }
        if !metadata.is_dir() {
            continue;
        }
        if depth >= 128 {
            return Err(SandboxError::Invalid(
                "sandbox protected tree exceeds 128 levels".into(),
            ));
        }
        for entry in fs::read_dir(&path).map_err(|error| {
            SandboxError::Invalid(format!("sandbox protected directory unavailable: {error}"))
        })? {
            if pending.len() >= remaining || pending.len() >= 4096 {
                return Err(SandboxError::Invalid(
                    "sandbox protected tree exceeds 65536 entries".into(),
                ));
            }
            let entry = entry.map_err(|error| {
                SandboxError::Invalid(format!("sandbox protected entry unavailable: {error}"))
            })?;
            pending.push((entry.path(), depth + 1));
        }
    }
    match linked
        .into_values()
        .find(|links| u64::try_from(links.seen.len()).map_or(true, |seen| seen < links.count))
    {
        Some(links) => Err(SandboxError::Invalid(format!(
            "sandbox protected file has hard-link aliases outside protected paths: {}. \
             Remove the other hard links, or install a copy instead of a link.",
            links.first.display()
        ))),
        None => Ok(()),
    }
}

/// Waive only a missing direct sibling in an installation directory outside
/// all writable roots. A path through another link may lead outside that directory.
fn missing_install_sibling(
    link: &Path,
    helper: &Path,
    protected: &[PathBuf],
    writable: &[PathBuf],
) -> bool {
    let Some(directory) = helper.parent() else {
        return false;
    };
    if link == helper
        || link.parent() != Some(directory)
        || writable
            .iter()
            .any(|root| directory.starts_with(root) || root.starts_with(directory))
    {
        return false;
    }
    let Ok(target) = fs::read_link(link) else {
        return false;
    };
    let target = directory.join(target);
    if target.parent() != Some(directory) {
        return false;
    }
    !protected
        .iter()
        .filter(|root| root.as_path() != directory)
        .any(|root| {
            [link, target.as_path()]
                .iter()
                .any(|path| path.starts_with(root) || root.starts_with(path))
        })
        && fs::symlink_metadata(&target)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

/// The record for one multi-link inode. A link count that changes during
/// the walk means the tree is being relinked, so the check refuses.
fn links<'a>(
    linked: &'a mut Linked,
    metadata: &fs::Metadata,
    path: &Path,
) -> Result<&'a mut Links, SandboxError> {
    let links = linked
        .entry((metadata.dev(), metadata.ino()))
        .or_insert_with(|| Links {
            count: metadata.nlink(),
            seen: BTreeSet::new(),
            first: path.to_path_buf(),
        });
    if links.count != metadata.nlink() {
        return Err(SandboxError::Invalid(format!(
            "sandbox protected file changed its hard links during the check: {}",
            path.display()
        )));
    }
    Ok(links)
}

/// Count one directory entry once, however many protected roots reach it.
fn record(linked: &mut Linked, metadata: &fs::Metadata, path: &Path) -> Result<(), SandboxError> {
    let parent =
        fs::metadata(path.parent().ok_or_else(|| {
            SandboxError::Invalid("sandbox protected file has no directory".into())
        })?)
        .map_err(|error| {
            SandboxError::Invalid(format!("sandbox protected directory unavailable: {error}"))
        })?;
    // The resolved path carries the stored spelling on case-insensitive volumes.
    let name = fs::canonicalize(path)
        .map_err(|error| {
            SandboxError::Invalid(format!("sandbox protected file unavailable: {error}"))
        })?
        .file_name()
        .ok_or_else(|| SandboxError::Invalid("sandbox protected file has no name".into()))?
        .to_owned();
    links(linked, metadata, path)?
        .seen
        .insert((parent.dev(), parent.ino(), name));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_inside_protected_trees_pass_and_one_outside_refuses() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!("grapt-aliases-{}", std::process::id()));
        let protected = root.join("bin");
        fs::create_dir_all(protected.join("deps"))?;
        let binary = protected.join("tool");
        fs::write(&binary, "image")?;
        fs::hard_link(&binary, protected.join("deps").join("tool-0123"))?;
        let accepted = check(std::slice::from_ref(&protected), &[], None);
        // The same tree named twice still counts each link once.
        let twice = check(&[protected.clone(), protected.clone()], &[], None);
        fs::hard_link(&binary, root.join("tool-elsewhere"))?;
        let refused = check(std::slice::from_ref(&protected), &[], None);
        // A second name for the same entry, through a linked parent, cannot
        // stand in for the link outside.
        std::os::unix::fs::symlink(&protected, root.join("view"))?;
        let renamed = check(
            &[protected.clone(), root.join("view").join("tool")],
            &[],
            None,
        );
        fs::remove_dir_all(&root)?;
        assert_eq!(accepted, Ok(()));
        assert_eq!(twice, Ok(()));
        assert!(refused.is_err_and(|reason| reason.to_string().contains("hard-link aliases")));
        assert!(renamed.is_err_and(|reason| reason.to_string().contains("hard-link aliases")));
        Ok(())
    }

    #[test]
    fn dangling_install_links_require_missing_siblings_outside_other_authority(
    ) -> std::io::Result<()> {
        use crate::tests::TempTree;
        use std::os::unix::fs::symlink;

        let TempTree(root) = &TempTree::new(&std::env::temp_dir())?;
        let install = root.join("bin");
        fs::create_dir(&install)?;
        let helper = install.join("helper");
        fs::write(&helper, "image")?;
        let link = install.join("alias");
        let missing = install.join("missing");
        symlink(&missing, install.join("chain"))?;
        for (case, target, writable, protected, accepted) in [
            ("direct sibling", missing.clone(), vec![], vec![], true),
            (
                "writable install",
                missing.clone(),
                vec![install.clone()],
                vec![],
                false,
            ),
            (
                "outside target",
                root.join("missing"),
                vec![],
                vec![],
                false,
            ),
            (
                "indirect target",
                install.join("chain"),
                vec![],
                vec![],
                false,
            ),
            (
                "protected target",
                missing,
                vec![],
                vec![install.join("missing/child")],
                false,
            ),
        ] {
            symlink(target, &link)?;
            let mut paths = vec![install.clone()];
            paths.extend(protected);
            let outcome = check(&paths, &writable, Some(&helper));
            assert_eq!(outcome.is_ok(), accepted, "{case}: {outcome:?}");
            fs::remove_file(&link)?;
        }
        Ok(())
    }

    #[test]
    fn a_link_count_that_changes_during_the_walk_refuses() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!("grapt-relink-{}", std::process::id()));
        fs::create_dir_all(&root)?;
        let binary = root.join("tool");
        fs::write(&binary, "image")?;
        fs::hard_link(&binary, root.join("twin"))?;
        let before = fs::symlink_metadata(&binary)?;
        fs::hard_link(&binary, root.join("third"))?;
        let after = fs::symlink_metadata(&binary)?;
        let mut linked = Linked::new();
        let first = record(&mut linked, &before, &binary);
        let second = record(&mut linked, &after, &root.join("twin"));
        fs::remove_dir_all(&root)?;
        assert_eq!(first, Ok(()));
        assert!(second.is_err_and(|reason| reason.to_string().contains("changed its hard links")));
        Ok(())
    }
}
