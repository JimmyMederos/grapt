//! Hard-link accounting for path-based carve-outs.
//!
//! A carve-out covers names, not files: another link to a covered file is an
//! alias the carve-out does not reach. A multi-link file is safe only when
//! every one of its links was reached inside the covered trees, as with a
//! lockfile and its twin in one credentials directory.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::SandboxError;

/// Only directories and links need traversal or census state. Stream ordinary
/// files through the platform link-count check without queuing their names.
/// A wide artifact shard therefore costs one iterator, even in a denied tree.
pub(crate) enum Visit {
    Leaf,
    Directory,
    Link,
}

#[derive(Default)]
pub(crate) struct Walk {
    charged: usize,
}

impl Walk {
    pub(crate) fn tree(
        &mut self,
        root: &Path,
        mut inspect: impl FnMut(&Path, usize) -> Result<Visit, SandboxError>,
    ) -> Result<(), SandboxError> {
        const MAX_DEPTH: usize = 128;
        const MAX_TRACKED: usize = 65_536;
        let mut stack = Vec::<std::fs::ReadDir>::new();
        let mut next = Some(root.to_owned());
        loop {
            let path = if let Some(path) = next.take() {
                path
            } else if let Some(entries) = stack.last_mut() {
                let Some(entry) = entries.next() else {
                    stack.pop();
                    continue;
                };
                entry
                    .map_err(|error| {
                        SandboxError::Invalid(format!(
                            "sandbox protected entry unavailable: {error}"
                        ))
                    })?
                    .path()
            } else {
                return Ok(());
            };
            let visit = inspect(&path, stack.len())?;
            if matches!(visit, Visit::Leaf) {
                continue;
            }
            self.charged += 1;
            if self.charged > MAX_TRACKED {
                return Err(SandboxError::Invalid(format!(
                    "sandbox alias check exceeds {MAX_TRACKED} directories and links at {}",
                    path.display()
                )));
            }
            if matches!(visit, Visit::Directory) {
                if stack.len() >= MAX_DEPTH {
                    return Err(SandboxError::Invalid(format!(
                        "sandbox protected tree exceeds {MAX_DEPTH} levels at {}",
                        path.display()
                    )));
                }
                stack.push(std::fs::read_dir(&path).map_err(|error| {
                    SandboxError::Invalid(format!(
                        "sandbox protected directory unavailable at {}: {error}",
                        path.display()
                    ))
                })?);
            }
        }
    }
}

/// The links of one file reached inside the covered trees.
struct Links<E> {
    count: u64,
    seen: BTreeSet<E>,
    first: PathBuf,
}

/// Multi-link files by physical identity `I`, each counting distinct
/// directory entries `E`, so a name reached from several roots counts once.
pub(crate) struct Census<I, E> {
    files: BTreeMap<I, Links<E>>,
}

/// A file's link count differed between two of its entries: the tree is
/// being relinked while it is checked.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Relinked;

impl<I: Ord, E: Ord> Census<I, E> {
    pub(crate) fn new() -> Self {
        Self {
            files: BTreeMap::new(),
        }
    }

    /// Note a multi-link file whose entries must all be reached later.
    #[cfg(unix)]
    pub(crate) fn require_links(
        &mut self,
        identity: I,
        count: u64,
        path: &Path,
    ) -> Result<(), Relinked> {
        self.links(identity, count, path).map(|_| ())
    }

    /// Count one directory entry of a multi-link file.
    pub(crate) fn record(
        &mut self,
        identity: I,
        count: u64,
        entry: E,
        path: &Path,
    ) -> Result<(), Relinked> {
        self.links(identity, count, path)?.seen.insert(entry);
        Ok(())
    }

    /// The first-reached path of a file whose reached entries differ from its
    /// link count. Fewer means a link lies outside; more means relinking.
    pub(crate) fn escaped(&self) -> Option<&Path> {
        self.files
            .values()
            .find(|links| u64::try_from(links.seen.len()) != Ok(links.count))
            .map(|links| links.first.as_path())
    }

    fn links(&mut self, identity: I, count: u64, path: &Path) -> Result<&mut Links<E>, Relinked> {
        let links = self.files.entry(identity).or_insert_with(|| Links {
            count,
            seen: BTreeSet::new(),
            first: path.to_path_buf(),
        });
        if links.count == count {
            Ok(links)
        } else {
            Err(Relinked)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_budget_counts_links_and_directories_only() -> Result<(), SandboxError> {
        let mut walk = Walk { charged: 65_536 };
        let root = Path::new("profile");
        walk.tree(root, |_, _| Ok(Visit::Leaf))?;
        let result = walk.tree(root, |_, _| Ok(Visit::Link));
        assert!(result.is_err_and(|error| error.message().contains("65536 directories and links")));
        Ok(())
    }

    /// The directory-entry key: parent identity and stored name.
    type Entry = (u64, &'static str);

    fn census(links: &[(u64, u64, Entry)]) -> Result<Option<PathBuf>, Relinked> {
        let mut census = Census::<u64, Entry>::new();
        for (identity, count, entry) in links {
            census.record(*identity, *count, *entry, Path::new(entry.1))?;
        }
        Ok(census.escaped().map(Path::to_path_buf))
    }

    #[test]
    fn a_lockfile_and_its_twin_inside_one_tree_are_complete() {
        let lock = (7, "pubring.db.lock");
        let twin = (7, ".#lk0x0000000a00006c90.host.11406");
        assert_eq!(census(&[(1, 2, lock), (1, 2, twin)]), Ok(None));
    }

    #[test]
    fn one_entry_reached_from_two_roots_counts_once() {
        let lock = (7, "pubring.db.lock");
        assert_eq!(
            census(&[(1, 2, lock), (1, 2, lock)]),
            Ok(Some(PathBuf::from("pubring.db.lock")))
        );
    }

    #[test]
    fn a_link_never_reached_escapes() {
        assert_eq!(
            census(&[(1, 2, (7, "inside"))]),
            Ok(Some(PathBuf::from("inside")))
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_expected_file_without_entries_escapes() {
        let mut expected = Census::<u64, Entry>::new();
        assert_eq!(expected.require_links(1, 2, Path::new("target")), Ok(()));
        assert_eq!(expected.escaped(), Some(Path::new("target")));
    }

    #[test]
    fn more_entries_than_links_or_a_changed_count_refuses() {
        let entries = [(1, 1, (7, "a")), (1, 1, (8, "b"))];
        assert_eq!(census(&entries), Ok(Some(PathBuf::from("a"))));
        assert_eq!(census(&[(1, 2, (7, "a")), (1, 3, (7, "b"))]), Err(Relinked));
    }
}
