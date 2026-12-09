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
use std::path::{Component, Path, PathBuf};

use crate::SandboxError;

#[cfg(target_os = "linux")]
mod physical;
#[cfg(not(target_os = "linux"))]
mod physical {
    /// Only Linux reads the mount table; elsewhere no target is proven
    /// uncreatable.
    pub(super) fn outside(
        _: &std::path::Path,
        _: &std::ffi::OsStr,
        _: &[&std::path::Path],
        _: &[&std::path::Path],
    ) -> bool {
        false
    }
}

/// Mounts a sandbox makes writable without any grant. A missing path below
/// one of them could be created by the sandboxed command itself.
const SANDBOX_MOUNTS: [&str; 3] = ["/dev", "/proc", "/tmp"];

/// The helper image whose installation directory is protected as a whole.
#[derive(Clone, Copy)]
pub(super) struct Install<'a> {
    pub(super) helper: &'a Path,
    /// The host root is mounted read-only, so a sandboxed command can create
    /// a path only below a writable root or a mount the sandbox makes itself.
    pub(super) read_only_host: bool,
}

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
    install: Option<Install<'_>>,
) -> Result<(), SandboxError> {
    check_links(paths, writable, install, false)
}

/// A symlink beneath a denied tree is hidden with its containing directory.
/// Only inode aliases of files stored in that tree can expose their contents.
pub(super) fn check_denied(paths: &[PathBuf]) -> Result<(), SandboxError> {
    check_links(paths, &[], None, true)
}

fn check_links(
    paths: &[PathBuf],
    writable: &[PathBuf],
    install: Option<Install<'_>>,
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
                        && install.is_some_and(|install| {
                            missing_install_sibling(&path, install, paths, writable)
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
/// all writable roots. Its target must be missing in that same directory, or,
/// when the host root is read-only, at a path no sandboxed command can create.
fn missing_install_sibling(
    link: &Path,
    install: Install<'_>,
    protected: &[PathBuf],
    writable: &[PathBuf],
) -> bool {
    let Some(directory) = install.helper.parent() else {
        return false;
    };
    if link == install.helper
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
    let separately_protected = protected
        .iter()
        .filter(|root| root.as_path() != directory)
        .any(|root| {
            [link, target.as_path()]
                .iter()
                .any(|path| path.starts_with(root) || root.starts_with(path))
        });
    if separately_protected {
        return false;
    }
    if target.parent() == Some(directory) {
        return fs::symlink_metadata(&target)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
    }
    install.read_only_host && uncreatable(&target, writable)
}

/// A missing absolute target whose deepest existing ancestor is a real
/// directory outside every writable root and sandbox mount. Nothing inside
/// the sandbox can create the first missing name below it.
///
/// A bind mount can show a root, or a directory inside one, at a path that
/// shares no prefix with it, so the path test is joined by two physical ones:
/// no directory above the creation point is a root by identity, and the
/// mount table places the creation point outside every root's subtree.
fn uncreatable(target: &Path, writable: &[PathBuf]) -> bool {
    if !target.is_absolute()
        || target
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return false;
    }
    let mut missing = None;
    for ancestor in target.ancestors().take(128) {
        match fs::symlink_metadata(ancestor) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => missing = Some(ancestor),
            Err(_) => return false,
            Ok(_) => {
                let (Some(missing), Ok(existing)) = (missing, fs::canonicalize(ancestor)) else {
                    return false;
                };
                let Some(name) = missing.file_name() else {
                    return false;
                };
                let created = existing.join(name);
                let roots = writable
                    .iter()
                    .map(PathBuf::as_path)
                    .chain(SANDBOX_MOUNTS.iter().map(Path::new))
                    .collect::<Vec<_>>();
                return existing.is_dir()
                    && !roots
                        .iter()
                        .any(|root| existing.starts_with(root) || root.starts_with(&created))
                    && no_root_above(&existing, &roots)
                    && physical::outside(
                        &existing,
                        name,
                        &writable.iter().map(PathBuf::as_path).collect::<Vec<_>>(),
                        &SANDBOX_MOUNTS.map(Path::new),
                    );
            }
        }
    }
    false
}

/// No directory from `existing` up to `/` is one of `roots` by device and
/// inode. Any metadata that cannot be read refuses.
fn no_root_above(existing: &Path, roots: &[&Path]) -> bool {
    let Ok(identities) = roots
        .iter()
        .map(|root| fs::metadata(root).map(|found| (found.dev(), found.ino())))
        .collect::<Result<Vec<_>, _>>()
    else {
        return false;
    };
    existing.ancestors().all(|ancestor| {
        fs::metadata(ancestor).is_ok_and(|found| !identities.contains(&(found.dev(), found.ino())))
    })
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

    /// Whether `bin/alias -> target` beside `bin/helper` passes the check.
    fn accepts(
        helper: &Path,
        target: &Path,
        writable: &[PathBuf],
        protected: &[PathBuf],
        read_only_host: bool,
    ) -> std::io::Result<bool> {
        let install = helper.parent().ok_or(std::io::ErrorKind::NotFound)?;
        let link = install.join("alias");
        std::os::unix::fs::symlink(target, &link)?;
        let mut paths = vec![install.to_path_buf()];
        paths.extend_from_slice(protected);
        let scope = Install {
            helper,
            read_only_host,
        };
        let outcome = check(&paths, writable, Some(scope));
        fs::remove_file(&link)?;
        Ok(outcome.is_ok())
    }

    fn install_tree(root: &Path) -> std::io::Result<PathBuf> {
        let install = root.join("bin");
        fs::create_dir(&install)?;
        let helper = install.join("helper");
        fs::write(&helper, "image")?;
        Ok(helper)
    }

    #[test]
    fn dangling_install_links_require_missing_siblings_outside_other_authority(
    ) -> std::io::Result<()> {
        use crate::tests::TempTree;

        let TempTree(root) = &TempTree::new(&std::env::temp_dir())?;
        let helper = install_tree(root)?;
        let install = root.join("bin");
        let missing = install.join("missing");
        std::os::unix::fs::symlink(&missing, install.join("chain"))?;
        let child = [install.join("missing/child")];
        assert!(
            accepts(&helper, &missing, &[], &[], false)?,
            "direct sibling"
        );
        assert!(!accepts(
            &helper,
            &missing,
            std::slice::from_ref(&install),
            &[],
            false
        )?);
        assert!(!accepts(&helper, &root.join("missing"), &[], &[], false)?);
        assert!(!accepts(&helper, &install.join("chain"), &[], &[], false)?);
        assert!(!accepts(&helper, &missing, &[], &child, false)?);
        Ok(())
    }

    #[test]
    fn absent_targets_beyond_the_install_pass_only_where_no_command_can_create_them(
    ) -> std::io::Result<()> {
        use crate::tests::TempTree;

        let TempTree(root) = &TempTree::new(&std::env::temp_dir())?;
        let helper = install_tree(root)?;
        let grant = root.join("grant");
        fs::create_dir(&grant)?;
        std::os::unix::fs::symlink(root.join("gone"), root.join("dangling"))?;
        let absent = PathBuf::from(format!("/grapt-absent-{}/tool", std::process::id()));
        let scratch = Path::new("/tmp").join(format!("grapt-absent-{}/tool", std::process::id()));
        assert!(accepts(&helper, &absent, &[], &[], true)?, "read-only host");
        assert!(
            !accepts(&helper, &absent, &[], &[], false)?,
            "writable host"
        );
        let below_grant = grant.join("missing/tool");
        assert!(
            !accepts(&helper, &below_grant, &[grant], &[], true)?,
            "grant"
        );
        assert!(
            !accepts(&helper, &scratch, &[], &[], true)?,
            "sandbox mount"
        );
        let through_link = root.join("dangling/tool");
        assert!(
            !accepts(&helper, &through_link, &[], &[], true)?,
            "dangling link"
        );
        Ok(())
    }

    #[test]
    fn a_root_reached_through_another_name_is_still_found_above() -> std::io::Result<()> {
        use crate::tests::TempTree;

        let TempTree(root) = &TempTree::new(&std::env::temp_dir())?;
        let grant = root.join("grant");
        fs::create_dir_all(grant.join("sub"))?;
        fs::create_dir(root.join("away"))?;
        let named = root.join("named");
        std::os::unix::fs::symlink(&grant, &named)?;
        assert!(!no_root_above(&grant.join("sub"), &[&named]));
        assert!(no_root_above(&root.join("away"), &[&named]));
        assert!(!no_root_above(&root.join("away"), &[&root.join("gone")]));
        Ok(())
    }

    const BIND_PROBE: &str = "GRAPT_ALIASES_BIND_PROBE";

    /// Runs where `view` shows `grant`, `inner` shows `grant/sub`, `plain`
    /// shows `away`, which is also mounted below the grant at `grant/data`,
    /// and `free` shows the unrelated `other`, each by a bind mount.
    #[test]
    fn bind_alias_probe() -> std::io::Result<()> {
        let Some(root) = std::env::var_os(BIND_PROBE).map(PathBuf::from) else {
            return Ok(());
        };
        let helper = root.join("bin/helper");
        let grant = [root.join("grant")];
        let cases = [
            ("view", false),
            ("inner", false),
            ("plain", false),
            ("free", true),
        ];
        for (view, waived) in cases {
            let target = root.join(view).join("missing/tool");
            assert_eq!(
                accepts(&helper, &target, &grant, &[], true)?,
                waived,
                "{view}"
            );
        }
        println!("{BIND_PROBE}_RAN");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_grant_shown_elsewhere_by_a_bind_mount_is_never_uncreatable(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::tests::TempTree;

        // Outside /tmp, so only the bind mounts decide each case.
        let image = std::env::current_exe()?;
        let TempTree(root) = &TempTree::new(image.parent().ok_or("test image has no directory")?)?;
        install_tree(root)?;
        let directories = [
            "grant/sub",
            "grant/data",
            "away",
            "other",
            "view",
            "inner",
            "plain",
            "free",
        ];
        for directory in directories {
            fs::create_dir_all(root.join(directory))?;
        }
        let mut bwrap = std::process::Command::new("/usr/bin/bwrap");
        bwrap.args(["--dev-bind", "/", "/"]);
        let binds = [
            ("grant", "view"),
            ("grant/sub", "inner"),
            ("away", "grant/data"),
            ("away", "plain"),
            ("other", "free"),
        ];
        for (source, view) in binds {
            bwrap
                .arg("--bind")
                .arg(root.join(source))
                .arg(root.join(view));
        }
        let output = bwrap
            .arg("--")
            .arg(&image)
            .args(["--exact", "aliases::tests::bind_alias_probe", "--nocapture"])
            .env(BIND_PROBE, root)
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(stdout.contains(&format!("{BIND_PROBE}_RAN")), "{stdout}");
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
