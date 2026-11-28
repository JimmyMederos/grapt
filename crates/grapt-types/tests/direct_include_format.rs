//! Reject Rust source stitched together by the built-in inclusion macro.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

#[path = "direct_include_format/capture.rs"]
mod capture;
#[path = "direct_include_format/cases.rs"]
mod cases;
#[path = "direct_include_format/ratchet.rs"]
mod ratchet;

use capture::{ignored_relatives, is_ignored};

// These caps bound this harness's memory and walk, not repository size;
// no_god_files is the size policy.
const MAX_DEPTH: usize = 12;
const MAX_DIRECTORIES: usize = 2_048;
const MAX_ENTRIES: usize = 16_384;
/// Bound on the ignored-path listing this harness will read from git's STDOUT.
///
/// Bounded like every other read here: an unbounded listing is an unbounded
/// allocation driven by whatever build artifacts happen to exist on the machine.
const MAX_IGNORED_LISTING_BYTES: usize = 256 * 1024;
/// Bound on git's STDERR while producing that listing.
///
/// A separate cap, because it bounds a separate pipe. The first version of this
/// code capped stdout and left stderr entirely unbounded — and did even that
/// after the fact. See [`capture_bounded`].
const MAX_IGNORED_STDERR_BYTES: usize = 64 * 1024;
const MAX_FILES: usize = 8_192;
const MAX_FILE_BYTES: usize = 1_048_576;
const MAX_TOTAL_FILE_BYTES: usize = 134_217_728;
const MAX_DIAGNOSTIC_BYTES: usize = 65_536;

#[derive(Debug)]
struct Inventory {
    files: BTreeMap<String, Vec<u8>>,
    directories: usize,
    entries: usize,
    ignored_skipped: usize,
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn add_bounded(current: &mut usize, amount: usize, cap: usize, label: &str) -> Result<(), String> {
    let next = current
        .checked_add(amount)
        .ok_or_else(|| format!("{label} count overflow"))?;
    if next > cap {
        return Err(format!("{label} exceeds bound {cap}: {next}"));
    }
    *current = next;
    Ok(())
}

fn read_bounded(path: &Path, cap: usize) -> Result<Vec<u8>, String> {
    let file = map_read_result(File::open(path), path, "open")?;
    let take = u64::try_from(cap)
        .map_err(|_| "read cap does not fit u64".to_owned())?
        .checked_add(1)
        .ok_or_else(|| "read cap overflow".to_owned())?;
    let mut bytes = Vec::new();
    map_read_result(file.take(take).read_to_end(&mut bytes), path, "read")?;
    if bytes.len() > cap {
        return Err(format!("{} exceeds byte bound {cap}", path.display()));
    }
    Ok(bytes)
}

fn map_read_result<T>(
    result: std::io::Result<T>,
    path: &Path,
    operation: &str,
) -> Result<T, String> {
    result.map_err(|error| format!("cannot {operation} {}: {error}", path.display()))
}

fn require_utf8<'a>(bytes: &'a [u8], path: &str) -> Result<&'a str, String> {
    std::str::from_utf8(bytes).map_err(|error| format!("{path} is not UTF-8: {error}"))
}

fn insert_case_folded(folded: &mut BTreeMap<String, String>, path: &str) -> Result<(), String> {
    let fold = path.to_ascii_lowercase();
    if let Some(previous) = folded.insert(fold, path.to_owned()) {
        return Err(format!("ASCII-case path collision: {previous} and {path}"));
    }
    Ok(())
}

fn is_link_or_reparse(path: &Path, kind: fs::FileType) -> Result<bool, String> {
    if kind.is_symlink() {
        return Ok(true);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let metadata = fs::symlink_metadata(path)
            .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
        Ok(metadata.file_attributes() & 0x400 != 0)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(false)
    }
}

fn normalized_relative(root: &Path, path: &Path) -> Result<String, String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|error| format!("cannot relativize {}: {error}", path.display()))?;
    let text = relative.to_string_lossy().replace('\\', "/");
    if text.bytes().any(|byte| !byte.is_ascii()) {
        return Err(format!("non-ASCII repository path is refused: {text}"));
    }
    Ok(text)
}

fn inventory(root: &Path) -> Result<Inventory, String> {
    let canonical_root = fs::canonicalize(root)
        .map_err(|error| format!("cannot canonicalize {}: {error}", root.display()))?;
    let ignored = ignored_relatives(root)?;
    let mut stack = vec![(root.to_path_buf(), 0_usize)];
    let mut directories = 1;
    let mut entries = 0;
    let mut total_bytes = 0;
    let mut ignored_skipped = 0;
    let mut files = BTreeMap::new();
    let mut folded = BTreeMap::new();
    while let Some((directory, depth)) = stack.pop() {
        let mut children = Vec::new();
        for entry in fs::read_dir(&directory)
            .map_err(|error| format!("cannot read {}: {error}", directory.display()))?
        {
            let entry = entry.map_err(|error| format!("cannot read directory entry: {error}"))?;
            let relative = normalized_relative(root, &entry.path())?;
            if relative == ".git" {
                continue;
            }
            if is_ignored(&relative, &ignored) {
                add_bounded(&mut ignored_skipped, 1, MAX_ENTRIES, "ignored entries")?;
                continue;
            }
            add_bounded(&mut entries, 1, MAX_ENTRIES, "entries")?;
            children.push(entry);
        }
        children.sort_by_key(fs::DirEntry::file_name);
        for entry in children.into_iter().rev() {
            let path = entry.path();
            let kind = entry
                .file_type()
                .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
            if is_link_or_reparse(&path, kind)? {
                return Err(format!(
                    "source inventory refuses link or reparse point {}",
                    path.display()
                ));
            }
            let resolved = fs::canonicalize(&path)
                .map_err(|error| format!("cannot resolve {}: {error}", path.display()))?;
            if !resolved.starts_with(&canonical_root) {
                return Err(format!(
                    "source inventory escapes the workspace: {}",
                    path.display()
                ));
            }
            if kind.is_dir() {
                let child_depth = depth
                    .checked_add(1)
                    .ok_or_else(|| "directory depth overflow".to_owned())?;
                if child_depth > MAX_DEPTH {
                    return Err(format!(
                        "directory depth exceeds {MAX_DEPTH}: {}",
                        path.display()
                    ));
                }
                add_bounded(&mut directories, 1, MAX_DIRECTORIES, "directories")?;
                stack.push((path, child_depth));
            } else if kind.is_file() && path.extension().is_some_and(|extension| extension == "rs")
            {
                if files.len() >= MAX_FILES {
                    return Err(format!("files exceeds bound {MAX_FILES}"));
                }
                let relative = normalized_relative(root, &path)?;
                insert_case_folded(&mut folded, &relative)?;
                let remaining_total = MAX_TOTAL_FILE_BYTES
                    .checked_sub(total_bytes)
                    .ok_or_else(|| "total file bytes already exceed bound".to_owned())?;
                let raw_bytes = read_bounded(&path, MAX_FILE_BYTES.min(remaining_total))?;
                add_bounded(
                    &mut total_bytes,
                    raw_bytes.len(),
                    MAX_TOTAL_FILE_BYTES,
                    "total file bytes",
                )?;
                require_utf8(&raw_bytes, &relative)?;
                files.insert(relative, raw_bytes);
            }
        }
    }
    Ok(Inventory {
        files,
        directories,
        entries,
        ignored_skipped,
    })
}

fn bounded_diagnostic(prefix: &str, details: &[&str]) -> Result<String, String> {
    let mut used = 0;
    add_bounded(
        &mut used,
        prefix.len(),
        MAX_DIAGNOSTIC_BYTES,
        "diagnostic bytes",
    )?;
    let mut message = prefix.to_owned();
    for detail in details {
        let detail_bytes = detail
            .len()
            .checked_add(2)
            .ok_or_else(|| "diagnostic detail length overflow".to_owned())?;
        add_bounded(
            &mut used,
            detail_bytes,
            MAX_DIAGNOSTIC_BYTES,
            "diagnostic bytes",
        )?;
        if message.len() > prefix.len() {
            message.push_str(", ");
        }
        message.push_str(detail);
    }
    Ok(message)
}
