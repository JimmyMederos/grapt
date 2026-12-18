//! Who may open the private migration stage on Windows: the system ACL
//! utility hardens its directory and reads the result back, and a volume
//! is excused only when it positively stores no ACLs at all.
use std::ffi::OsStr;
use std::path::Path;
#[cfg(windows)]
use std::{io, path::PathBuf};

/// Remove every inherited grant and replace the OWNER RIGHTS grant, for the
/// directory and what it will hold.
#[cfg(windows)]
pub(super) fn harden(path: &Path) -> io::Result<()> {
    let args = ["/inheritance:r", "/grant:r", "*S-1-3-4:(OI)(CI)F", "/L"];
    icacls(path, &args.map(OsStr::new))
}

/// Refuse a directory whose security descriptor grants anything beyond
/// OWNER RIGHTS, such as an explicit grant an existing directory kept
/// through hardening, read as the system saves it: SDDL, which names
/// trustees by SID, never by a localized account name. OWNER RIGHTS grants
/// only the owner, so listing the directory then proves this account owns it.
#[cfg(windows)]
pub(super) fn verify(path: &Path) -> io::Result<()> {
    use std::io::Read;
    let private = tempfile::Builder::new().prefix("grapt-acl-").tempdir()?;
    let saved = private.path().join("acl");
    icacls(
        path,
        &[OsStr::new("/save"), saved.as_os_str(), OsStr::new("/L")],
    )?;
    let mut sddl = Vec::new();
    std::fs::File::open(&saved)?
        .take(64 * 1024)
        .read_to_end(&mut sddl)?;
    drop(private);
    if !owner_rights_only(&sddl) {
        return Err(io::Error::other(
            "migration staging grants access to another account",
        ));
    }
    std::fs::read_dir(path).map(drop)
}

/// Run the system ACL utility with a bound, draining what it prints.
#[cfg(windows)]
fn icacls(path: &Path, args: &[&OsStr]) -> io::Result<()> {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    let system = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())
        .ok_or_else(|| io::Error::other("Windows system root is unavailable"))?;
    let mut child = Command::new(system.join("System32").join("icacls.exe"))
        .arg(std::path::absolute(path)?)
        .args(args)
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    // Drain the listing beside the bound, so a long one never stalls it.
    let listing = child.stdout.take().map(|stdout| {
        std::thread::spawn(move || {
            let mut shown = Vec::new();
            stdout
                .take(64 * 1024)
                .read_to_end(&mut shown)
                .map(|_| shown)
        })
    });
    // About thirty seconds of 20 ms polls.
    for _ in 0..1_500 {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                return Err(io::Error::other(format!("icacls refused: {status}")));
            }
            if let Some(listing) = listing {
                listing
                    .join()
                    .map_err(|_| io::Error::other("icacls output was lost"))??;
            }
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let _killed = child.kill();
    let _reaped = child.wait();
    Err(io::Error::from(io::ErrorKind::TimedOut))
}

/// Whether a directory's security descriptor, as `icacls /save` writes it
/// (UTF-16LE: the directory's name on one line, its SDDL on the next), is a
/// protected DACL holding exactly one entry: allow full control to OWNER
/// RIGHTS (`OW`, S-1-3-4), inherited by files and folders and not itself
/// inherited. Any other trustee, a deny, an inherited, object or second
/// entry, or an unprotected DACL refuses it. A SACL after it, such as a
/// mandatory label, grants nothing and is not read.
#[cfg(any(windows, test))]
pub(in crate::persistence::migration_engine) fn owner_rights_only(saved: &[u8]) -> bool {
    let Some(text) = utf16le(saved) else {
        return false;
    };
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let (Some(_name), Some(sddl), None) = (lines.next(), lines.next(), lines.next()) else {
        return false;
    };
    let Some(dacl) = sddl.strip_prefix("D:") else {
        return false;
    };
    let start = dacl.find('(').unwrap_or(dacl.len());
    let (flags, mut rest) = dacl.split_at(start);
    let mut entries = Vec::new();
    while let Some(entry) = rest.strip_prefix('(') {
        let Some((entry, after)) = entry.split_once(')') else {
            return false;
        };
        entries.push(entry);
        rest = after;
    }
    protected(flags)
        && (rest.is_empty() || rest.starts_with("S:"))
        && matches!(entries.as_slice(), [entry] if owner_rights_entry(entry))
}

/// UTF-16LE text, without a byte order mark; nothing if it is not that.
#[cfg(any(windows, test))]
fn utf16le(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(2) {
        return None;
    }
    let units = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
    let text = char::decode_utf16(units)
        .collect::<Result<String, _>>()
        .ok()?;
    Some(text.trim_start_matches('\u{feff}').to_owned())
}

/// DACL flags that include P (protected) and otherwise only AI or AR.
#[cfg(any(windows, test))]
fn protected(mut flags: &str) -> bool {
    let mut protected = false;
    while !flags.is_empty() {
        if let Some(rest) = flags.strip_prefix('P') {
            protected = true;
            flags = rest;
        } else if let Some(rest) = flags.strip_prefix("AI").or(flags.strip_prefix("AR")) {
            flags = rest;
        } else {
            return false;
        }
    }
    protected
}

/// `A;OICI;FA;;;OW`, in either flag order, with the SID or full-access mask
/// spelled out.
#[cfg(any(windows, test))]
fn owner_rights_entry(entry: &str) -> bool {
    matches!(
        entry.split(';').collect::<Vec<_>>().as_slice(),
        ["A", "OICI" | "CIOI", rights, "", "", "OW" | "S-1-3-4"]
            if *rights == "FA" || rights.eq_ignore_ascii_case("0x1f01ff")
    )
}

/// Whether the volume holding `path` is positively one that stores no ACLs.
/// A volume that cannot be identified is taken to store them.
#[cfg(windows)]
pub(super) fn lacks_persistent_acls(path: &Path) -> bool {
    // Through junctions and other reparse points to the volume that holds it.
    let Ok(path) = path.canonicalize() else {
        return false;
    };
    let disks =
        sysinfo::Disks::new_with_refreshed_list_specifics(sysinfo::DiskRefreshKind::nothing());
    let mounts = disks
        .list()
        .iter()
        .map(|disk| (disk.mount_point(), disk.file_system()));
    file_system_of(&path, mounts).is_some_and(acl_free_file_system)
}

/// The file system of the deepest mount point holding `path`, matched as
/// Windows names them: no verbatim prefix, either separator, ASCII case
/// folded, whole components. A path on no drive, UNC included, has none.
#[cfg(any(windows, test))]
pub(in crate::persistence::migration_engine) fn file_system_of<'a>(
    path: &Path,
    mounts: impl Iterator<Item = (&'a Path, &'a OsStr)>,
) -> Option<&'a OsStr> {
    let path = on_drive(path)?;
    mounts
        .filter_map(|(mount, file_system)| Some((on_drive(mount)?, file_system)))
        .filter(|(mount, _)| path.starts_with(mount.as_str()))
        .max_by_key(|(mount, _)| mount.len())
        .map(|(_, file_system)| file_system)
}

/// `path` with a normalized drive prefix in ASCII upper case, when it names a drive.
#[cfg(any(windows, test))]
fn on_drive(path: &Path) -> Option<String> {
    let path = path.to_str()?.replace('/', "\\");
    let mut path = path
        .strip_prefix(r"\\?\")
        .unwrap_or(&path)
        .to_ascii_uppercase();
    if !matches!(path.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic()) {
        return None;
    }
    if !path.ends_with('\\') {
        path.push('\\');
    }
    Some(path)
}

/// The FAT family has no persistent ACLs. NTFS, ReFS and every file system
/// not named here are treated as keeping them.
#[cfg(any(windows, test))]
pub(in crate::persistence::migration_engine) fn acl_free_file_system(name: &OsStr) -> bool {
    ["FAT", "FAT12", "FAT16", "FAT32", "exFAT"]
        .iter()
        .any(|fat| name.eq_ignore_ascii_case(fat))
}
