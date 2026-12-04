//! Reject protected inode aliases before installing path-based containment.
//!
//! A read-only bind covers names, so another link to a protected inode could
//! still change it. A multi-link file is accepted only when every one of its
//! links lies inside the protected trees, as with a build tool's uplifted
//! binary and its hashed twin in one protected directory.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The links seen inside the protected trees for one multi-link inode.
struct Links {
    count: u64,
    seen: BTreeSet<PathBuf>,
    first: PathBuf,
}

pub(super) fn check(paths: &[PathBuf], writable: &[PathBuf]) -> Result<(), String> {
    let mut pending = paths
        .iter()
        .map(|path| (path.clone(), 0))
        .collect::<Vec<_>>();
    let mut linked = BTreeMap::<(u64, u64), Links>::new();
    let mut remaining = 65_536_usize;
    while let Some((path, depth)) = pending.pop() {
        remaining = remaining
            .checked_sub(1)
            .ok_or("sandbox protected tree exceeds 65536 entries")?;
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("sandbox protected metadata unavailable: {error}")),
        };
        if metadata.is_file() && metadata.nlink() != 1 {
            record(&mut linked, &metadata, &path)?;
        }
        if metadata.is_symlink() {
            let target = fs::canonicalize(&path)
                .map_err(|error| format!("sandbox protected link unavailable: {error}"))?;
            let target_metadata = fs::metadata(&target)
                .map_err(|error| format!("sandbox protected link target unavailable: {error}"))?;
            if target_metadata.is_dir() || writable.iter().any(|root| target.starts_with(root)) {
                return Err(format!(
                    "sandbox protected link exposes a mutable or unbounded target: {}",
                    path.display()
                ));
            }
            // A target link only counts once the walk reaches it under its own name.
            if target_metadata.is_file() && target_metadata.nlink() != 1 {
                linked
                    .entry((target_metadata.dev(), target_metadata.ino()))
                    .or_insert_with(|| Links {
                        count: target_metadata.nlink(),
                        seen: BTreeSet::new(),
                        first: path.clone(),
                    });
            }
        }
        if !metadata.is_dir() {
            continue;
        }
        if depth >= 128 {
            return Err("sandbox protected tree exceeds 128 levels".into());
        }
        for entry in fs::read_dir(&path)
            .map_err(|error| format!("sandbox protected directory unavailable: {error}"))?
        {
            if pending.len() >= remaining || pending.len() >= 4096 {
                return Err("sandbox protected tree exceeds 65536 entries".into());
            }
            let entry =
                entry.map_err(|error| format!("sandbox protected entry unavailable: {error}"))?;
            pending.push((entry.path(), depth + 1));
        }
    }
    match linked
        .into_values()
        .find(|links| u64::try_from(links.seen.len()).map_or(true, |seen| seen < links.count))
    {
        Some(links) => Err(format!(
            "sandbox protected file has hard-link aliases outside protected paths: {}. \
             Remove the other hard links, or install a copy instead of a link.",
            links.first.display()
        )),
        None => Ok(()),
    }
}

/// Count one directory entry once, however many protected roots reach it.
fn record(
    linked: &mut BTreeMap<(u64, u64), Links>,
    metadata: &fs::Metadata,
    path: &Path,
) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or("sandbox protected file has no directory")?;
    let entry = fs::canonicalize(parent)
        .map_err(|error| format!("sandbox protected directory unavailable: {error}"))?
        .join(
            path.file_name()
                .ok_or("sandbox protected file has no name")?,
        );
    linked
        .entry((metadata.dev(), metadata.ino()))
        .or_insert_with(|| Links {
            count: metadata.nlink(),
            seen: BTreeSet::new(),
            first: path.to_path_buf(),
        })
        .seen
        .insert(entry);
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
        let accepted = check(std::slice::from_ref(&protected), &[]);
        // The same tree named twice still counts each link once.
        let twice = check(&[protected.clone(), protected.clone()], &[]);
        fs::hard_link(&binary, root.join("tool-elsewhere"))?;
        let refused = check(std::slice::from_ref(&protected), &[]);
        fs::remove_dir_all(&root)?;
        assert_eq!(accepted, Ok(()));
        assert_eq!(twice, Ok(()));
        assert!(refused.is_err_and(|reason| reason.contains("hard-link aliases")));
        Ok(())
    }
}
