//! Where a directory lives on its filesystem, whichever mount shows it.
//!
//! A bind mount gives a directory a second path, so no path prefix can say
//! whether one directory lies inside another. The mount table can: each mount
//! names its filesystem and the subtree of that filesystem it shows.
//!
//! Identity is only comparable within one superblock. A network or FUSE
//! filesystem can show the same files under another device, and an overlay
//! can share layers, so a mount of any of those kinds refuses.
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, StatxFlags, CWD};

/// A mount table larger than this is refused rather than read in part.
const TABLE_BOUND: u64 = 16 << 20;

/// A directory as its filesystem stores it.
struct Placement<'a> {
    device: &'a [u8],
    path: PathBuf,
}

impl Placement<'_> {
    fn within(&self, other: &Placement<'_>) -> bool {
        self.device == other.device && self.path.starts_with(&other.path)
    }
}

struct Mount {
    device: Vec<u8>,
    root: PathBuf,
    point: PathBuf,
    /// The filesystem can alias files across devices.
    aliasing: bool,
}

impl Mount {
    /// Everything this mount shows, if its identity can be trusted.
    fn shown(&self) -> Option<Placement<'_>> {
        (!self.aliasing && self.root.is_absolute()).then(|| Placement {
            device: &self.device,
            path: self.root.clone(),
        })
    }
}

/// Filesystem types whose files may be reachable under another device.
fn aliasing(kind: &[u8]) -> bool {
    matches!(
        kind,
        b"fuse" | b"fuseblk" | b"overlay" | b"9p" | b"virtiofs" | b"cifs" | b"smb3" | b"ceph"
    ) || kind.starts_with(b"fuse.")
        || kind.starts_with(b"nfs")
}

/// The calling process's mounts, by mount ID.
struct Mounts(BTreeMap<u64, Mount>);

impl Mounts {
    fn read() -> Option<Self> {
        let mut table = Vec::new();
        std::fs::File::open("/proc/self/mountinfo")
            .ok()?
            .take(TABLE_BOUND + 1)
            .read_to_end(&mut table)
            .ok()?;
        if u64::try_from(table.len()).map_or(true, |length| length > TABLE_BOUND) {
            return None;
        }
        Self::parse(&table)
    }

    /// Any line that does not parse refuses the whole table.
    fn parse(table: &[u8]) -> Option<Self> {
        let mut mounts = BTreeMap::new();
        for line in table.split(|byte| *byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            let mut fields = line.split(|byte| *byte == b' ');
            let id = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
            let _parent = fields.next()?;
            let device = fields.next()?.to_vec();
            let root = unescape(fields.next()?)?;
            let point = unescape(fields.next()?)?;
            // Optional fields end at a lone `-`; the filesystem type follows.
            fields.by_ref().find(|field| *field == b"-")?;
            let kind = fields.next()?;
            let mount = Mount {
                device,
                root,
                point,
                aliasing: aliasing(kind),
            };
            if mounts.insert(id, mount).is_some() {
                return None;
            }
        }
        Some(Self(mounts))
    }

    /// Where the canonical directory `path` lives.
    fn place(&self, path: &Path) -> Option<Placement<'_>> {
        let stat = rustix::fs::statx(CWD, path, AtFlags::empty(), StatxFlags::MNT_ID).ok()?;
        if !StatxFlags::from_bits_retain(stat.stx_mask).contains(StatxFlags::MNT_ID) {
            return None;
        }
        let mount = self.0.get(&stat.stx_mnt_id)?;
        let below = path.strip_prefix(&mount.point).ok()?;
        let shown = mount.shown()?;
        Some(Placement {
            path: shown.path.join(below),
            ..shown
        })
    }

    /// Where `root` lives and, when it is bound recursively, everything
    /// mounted at or below it, which becomes writable with the root.
    fn reach(&self, root: &Path, recursive: bool) -> Option<Vec<Placement<'_>>> {
        let root = std::fs::canonicalize(root).ok()?;
        let mut reached = vec![self.place(&root)?];
        if recursive {
            for mount in self
                .0
                .values()
                .filter(|mount| mount.point.starts_with(&root))
            {
                reached.push(mount.shown()?);
            }
        }
        Some(reached)
    }
}

/// Decode the octal escapes the kernel writes for space, tab, newline and
/// backslash in a mount table path.
fn unescape(field: &[u8]) -> Option<PathBuf> {
    let mut bytes = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((&byte, tail)) = rest.split_first() {
        rest = tail;
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        let (digits, tail) = rest.split_at_checked(3)?;
        if !digits.iter().all(|digit| (b'0'..=b'7').contains(digit)) {
            return None;
        }
        bytes.push(u8::from_str_radix(std::str::from_utf8(digits).ok()?, 8).ok()?);
        rest = tail;
    }
    Some(PathBuf::from(OsString::from_vec(bytes)))
}

/// Whether creating `name` in the canonical directory `existing` stays out of
/// every root, judged where the filesystem stores each of them. A writable
/// root is bound recursively, so mounts below it count as the root; a fresh
/// sandbox mount hides the host mounts below it. Anything that cannot be
/// placed refuses.
pub(super) fn outside(existing: &Path, name: &OsStr, writable: &[&Path], fresh: &[&Path]) -> bool {
    let Some(mounts) = Mounts::read() else {
        return false;
    };
    let Some(here) = mounts.place(existing) else {
        return false;
    };
    let created = Placement {
        device: here.device,
        path: here.path.join(name),
    };
    writable
        .iter()
        .map(|root| (*root, true))
        .chain(fresh.iter().map(|root| (*root, false)))
        .all(|(root, recursive)| {
            mounts.reach(root, recursive).is_some_and(|reached| {
                reached
                    .iter()
                    .all(|there| !here.within(there) && !there.within(&created))
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_maps_bound_subtrees_and_refuses_what_it_cannot_read() {
        let table = b"21 1 8:2 / / rw - ext4 /dev/sda2 rw\n\
                      30 21 8:2 /srv/w\\040x /mnt/view rw - ext4 /dev/sda2 rw\n";
        let mounts = Mounts::parse(table);
        let view = mounts.as_ref().and_then(|mounts| mounts.0.get(&30));
        assert!(view.is_some_and(|view| view.root == Path::new("/srv/w x")
            && view.point == Path::new("/mnt/view")
            && view.device == b"8:2"
            && !view.aliasing));
        let shared = Mounts::parse(b"21 1 0:50 / /srv rw shared:1 - fuse.sshfs host:/ rw\n");
        let shared = shared.as_ref().and_then(|mounts| mounts.0.get(&21));
        assert!(shared.is_some_and(|mount| mount.aliasing && mount.shown().is_none()));
        assert!(!aliasing(b"fusectl") && aliasing(b"nfs4") && aliasing(b"overlay"));
        for broken in [
            &b"21 1 8:2 / /a\\04 rw\n"[..],
            b"21 1 8:2 / /a\\089 rw\n",
            b"21 1 8:2 / / rw\n21 1 8:2 / /b rw\n",
            b"x 1 8:2 / / rw\n",
            b"21 1 8:2 /\n",
            b"21 1 8:2 / / rw ext4 /dev/sda2 rw\n",
        ] {
            assert!(Mounts::parse(broken).is_none());
        }
    }

    #[test]
    fn a_placement_inside_another_needs_the_same_device() {
        let at = |device: &'static [u8], path: &str| Placement {
            device,
            path: PathBuf::from(path),
        };
        assert!(at(b"8:2", "/srv/w/sub").within(&at(b"8:2", "/srv/w")));
        assert!(!at(b"8:3", "/srv/w/sub").within(&at(b"8:2", "/srv/w")));
        assert!(!at(b"8:2", "/srv/wx").within(&at(b"8:2", "/srv/w")));
    }
}
