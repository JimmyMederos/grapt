// Copyright 2025 OpenAI. Licensed under the Apache License, Version 2.0.
// Best-effort entry handling and explicit partial-result reporting. Grapt retains its bounded,
// deterministic traversal and authorized workspace effect path.
//! Deterministic, bounded traversal shared by glob and literal grep.
//!
//! The application resolves and authorizes the workspace and search scope before
//! calling these effects; traversal rechecks links while executing the approved scope.

#[cfg(test)]
mod bounded_read_tests;
mod error;
mod ignore_rules;
mod list;
mod pattern;

pub use error::{OutputError, PathRefusal, SearchError, SearchIo};
pub use ignore_rules::IgnoreError;
pub use list::list;
pub use pattern::{validate_glob, ClassError, GlobError};

use self::error::io_reason;
use super::FILE_EFFECT_MAX_BYTES;
use super::{is_link, reject_links};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use self::ignore_rules::Rules;
use self::ignore_rules::{ignored, load as load_ignore};
use self::pattern::Glob;

pub const RESULT_LIMIT: u64 = 1_000;
pub const OUTPUT_BYTES: usize = 256 * 1024;
pub const PATH_BYTES: usize = 4096;

const ENTRIES: usize = 10_000;
const DEPTH: usize = 32;
const SCAN_BYTES: u64 = 16 * 1024 * 1024;
/// Long lines (minified or generated code) return a prefix; read_lines has the rest.
const MATCH_TEXT_BYTES: usize = 1024;
/// Grep output outside its two row arrays: keys, counts and the truncation hint.
const ENVELOPE_BYTES: usize = 1024;

/// The project directory name from before the product rename. Repositories
/// may still hold one, and it is excluded whichever name is in use.
const LEGACY_PROJECT_DIRECTORY: &str = ".secode"; // grapt-rename: keep

pub fn excluded(name: &str) -> bool {
    [
        ".git",
        ".grapt",
        LEGACY_PROJECT_DIRECTORY,
        ".stateengine",
        ".codex",
    ]
    .iter()
    .any(|protected| {
        if cfg!(windows) {
            name.eq_ignore_ascii_case(protected)
        } else {
            name == *protected
        }
    })
}

#[derive(Default)]
struct Scan {
    files: Vec<(PathBuf, String)>,
    skipped: Vec<serde_json::Value>,
    skipped_bytes: usize,
    ignored: usize,
}

impl Scan {
    fn skip(&mut self, path: &str, reason: &str) -> Result<(), SearchError> {
        let row = serde_json::json!({"path":path,"reason":reason});
        // The row plus its array separator.
        self.skipped_bytes += serde_json::to_vec(&row).map_err(output)?.len() + 1;
        if self.skipped.len() >= RESULT_LIMIT as usize || self.skipped_bytes > OUTPUT_BYTES / 2 {
            return Err(refused(PathRefusal::SkippedBound, path));
        }
        self.skipped.push(row);
        Ok(())
    }
}

fn display_path(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(relative) if relative.as_os_str().is_empty() => ".".to_owned(),
        Ok(relative) => relative
            .to_str()
            .map_or_else(|| format!("{relative:?}"), |text| text.replace('\\', "/")),
        Err(_) => "<outside workspace>".to_owned(),
    }
}

fn refused(refusal: PathRefusal, display: &str) -> SearchError {
    SearchError::Path {
        refusal,
        display: display.to_owned(),
    }
}

fn output(error: impl Into<OutputError>) -> SearchError {
    SearchError::Output {
        source: error.into(),
        scope: None,
    }
}

/// One authorized walk: where it starts and what it must step around.
pub struct Scope<'a> {
    /// The authorized base result paths are relative to.
    pub root: &'a Path,
    /// The directory, or for grep the one file, the caller authorized.
    pub path: &'a Path,
    pub include_ignored: bool,
    /// Whether a path below the scope needs its own authorization, as a
    /// credential store does. The walk reports it as skipped and never enters it.
    pub withheld: &'a dyn Fn(&Path) -> bool,
}

impl std::fmt::Debug for Scope<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Scope")
            .field("root", &self.root)
            .field("path", &self.path)
            .field("include_ignored", &self.include_ignored)
            .finish_non_exhaustive()
    }
}

/// Why a withheld entry is missing from a result: only a request naming it can
/// be decided.
const WITHHELD: &str = "private-path-not-searched";

struct ScopePolicy {
    rules: Vec<Arc<Rules>>,
    exclusion: Option<(PathBuf, &'static str)>,
}

fn scope_policy(
    scope: &Scope<'_>,
    count: &mut usize,
    bytes: &mut usize,
) -> Result<ScopePolicy, SearchError> {
    let (root, include_ignored) = (scope.root, scope.include_ignored);
    let relative = scope
        .path
        .strip_prefix(root)
        .map_err(|_| SearchError::Refused("scope escaped workspace"))?;
    let mut policy = ScopePolicy {
        rules: Vec::new(),
        exclusion: None,
    };
    let mut ancestor = root.to_path_buf();
    if !include_ignored {
        if let Some(rule) = load_ignore(&ancestor, count, bytes)? {
            policy.rules.push(Arc::new(rule));
        }
    }
    for component in relative.components() {
        ancestor.push(component);
        let name = component
            .as_os_str()
            .to_str()
            .ok_or(SearchError::Refused("scope path is not UTF-8"))?;
        if excluded(name) {
            policy.exclusion = Some((ancestor, "protected-control-scope"));
            return Ok(policy);
        }
        if !include_ignored {
            if let Some(rule) = load_ignore(&ancestor, count, bytes)? {
                policy.rules.push(Arc::new(rule));
            }
        }
    }
    Ok(policy)
}

fn files(
    scope: &Scope<'_>,
    pattern: &str,
    exclusions: &[String],
    tolerant: bool,
) -> Result<Scan, SearchError> {
    let (root, include_ignored) = (scope.root, scope.include_ignored);
    let glob = Glob::new(pattern)?;
    let exclusions = exclusions
        .iter()
        .map(|pattern| Glob::new(pattern))
        .collect::<Result<Vec<_>, _>>()?;
    let walk = SearchWalk {
        scope,
        glob,
        exclusions,
        tolerant,
    };
    let mut visited = 0;
    let mut scan = Scan::default();
    let mut ignore_files = 0_usize;
    let mut ignore_bytes = 0_usize;
    let policy = scope_policy(scope, &mut ignore_files, &mut ignore_bytes)?;
    if let Some((path, reason)) = policy.exclusion {
        scan.ignored = 1;
        scan.skip(&display_path(root, &path), reason)?;
        return Ok(scan);
    }
    let mut pending = vec![(scope.path.to_path_buf(), 0, policy.rules)];
    while let Some((directory, depth, mut rules)) = pending.pop() {
        let directory_relative = directory.strip_prefix(root).map_err(|_| {
            SearchError::Refused("search directory escaped workspace: <outside workspace>")
        })?;
        if let Err(error) = reject_links(root, directory_relative) {
            if tolerant {
                scan.skip(&display_path(root, &directory), &error.to_string())?;
                continue;
            }
            return Err(error.into());
        }
        if !include_ignored && directory != scope.path {
            if let Some(rule) = load_ignore(&directory, &mut ignore_files, &mut ignore_bytes)? {
                rules.push(Arc::new(rule));
            }
        }
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if tolerant => {
                scan.skip(&display_path(root, &directory), io_reason(&error))?;
                continue;
            }
            Err(source) => {
                return Err(SearchError::Io {
                    op: SearchIo::Directory,
                    display: display_path(root, &directory),
                    source,
                })
            }
        };
        for entry in entries {
            visited += 1;
            if visited > ENTRIES {
                return Err(refused(
                    PathRefusal::EntryBound,
                    &display_path(root, &directory),
                ));
            }
            if let Some(path) = walk.visit_entry(entry, &directory, depth, &rules, &mut scan)? {
                pending.push((path, depth + 1, rules.clone()));
            }
        }
    }
    scan.files.sort_by(|left, right| left.1.cmp(&right.1));
    Ok(scan)
}

struct SearchWalk<'a> {
    scope: &'a Scope<'a>,
    glob: Glob,
    exclusions: Vec<Glob>,
    tolerant: bool,
}

impl SearchWalk<'_> {
    fn visit_entry(
        &self,
        entry: std::io::Result<std::fs::DirEntry>,
        directory: &Path,
        depth: usize,
        rules: &[Arc<Rules>],
        scan: &mut Scan,
    ) -> Result<Option<PathBuf>, SearchError> {
        let Some(entry) = self.entry_path(entry, directory, scan)? else {
            return Ok(None);
        };
        let SearchEntry {
            path,
            name,
            display,
            relative,
        } = entry;
        if self
            .exclusions
            .iter()
            .any(|exclusion| exclusion.matches(&relative))
        {
            scan.skip(&display, "excluded")?;
            return Ok(None);
        }
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if self.tolerant => {
                scan.skip(&display, io_reason(&error))?;
                return Ok(None);
            }
            Err(source) => {
                return Err(SearchError::Io {
                    op: SearchIo::Metadata,
                    display,
                    source,
                })
            }
        };
        if (metadata.is_dir() && ignore_rules::build_directory(&name))
            || (!self.scope.include_ignored && ignored(rules, &path, &name, metadata.is_dir()))
        {
            scan.ignored += 1;
            return Ok(None);
        }
        if (self.scope.withheld)(&path) {
            scan.skip(&display, WITHHELD)?;
            return Ok(None);
        }
        if is_link(&metadata) {
            if self.tolerant {
                scan.skip(&display, "symlink-or-reparse-point")?;
                return Ok(None);
            }
            return Err(refused(PathRefusal::Linked, &display));
        }
        if metadata.is_dir() {
            if !self.glob.may_descend(&relative) {
                return Ok(None);
            }
            if depth >= DEPTH {
                return Err(refused(PathRefusal::DepthBound, &display));
            }
            return Ok(Some(path));
        } else if metadata.is_file() && self.glob.matches(&relative) {
            let workspace_path = path
                .strip_prefix(self.scope.root)
                .map_err(|_| refused(PathRefusal::FileEscapedWorkspace, &display))?
                .to_str()
                .ok_or_else(|| refused(PathRefusal::NotUtf8, &display))?
                .replace('\\', "/");
            if workspace_path.len() > PATH_BYTES {
                return Err(refused(PathRefusal::PathBound, &display));
            }
            scan.files.push((path, workspace_path));
        } else if !metadata.is_file() {
            if self.tolerant {
                scan.skip(&display, "non-regular")?;
                return Ok(None);
            }
            return Err(refused(PathRefusal::NonRegular, &display));
        }
        Ok(None)
    }

    fn entry_path(
        &self,
        entry: std::io::Result<std::fs::DirEntry>,
        directory: &Path,
        scan: &mut Scan,
    ) -> Result<Option<SearchEntry>, SearchError> {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if self.tolerant => {
                scan.skip(&display_path(self.scope.root, directory), io_reason(&error))?;
                return Ok(None);
            }
            Err(source) => {
                return Err(SearchError::EntryUnreadable {
                    display: display_path(self.scope.root, directory),
                    source,
                })
            }
        };
        let path = entry.path();
        let display = display_path(self.scope.root, &path);
        let name = match entry.file_name().into_string() {
            Ok(name) => name,
            Err(_) if self.tolerant => {
                scan.skip(&display, "filename-not-utf8")?;
                return Ok(None);
            }
            Err(_) => return Err(refused(PathRefusal::FilenameNotUtf8, &display)),
        };
        if excluded(&name) {
            return Ok(None);
        }
        if name.contains(['\\', ':']) {
            return Err(refused(PathRefusal::NotPortable, &display));
        }
        let relative = path
            .strip_prefix(self.scope.path)
            .map_err(|_| refused(PathRefusal::EntryEscapedScope, &display))?
            .to_str()
            .ok_or_else(|| refused(PathRefusal::NotUtf8, &display))?
            .replace('\\', "/");
        if relative.len() > PATH_BYTES {
            return Err(refused(PathRefusal::PathBound, &display));
        }
        Ok(Some(SearchEntry {
            path,
            name,
            display,
            relative,
        }))
    }
}

struct SearchEntry {
    path: PathBuf,
    name: String,
    display: String,
    relative: String,
}

pub fn glob(
    scope: &Scope<'_>,
    pattern: &str,
    limit: u64,
    exclusions: &[String],
) -> Result<Vec<u8>, SearchError> {
    let mut scan = files(scope, pattern, exclusions, false)?;
    let total = scan.files.len();
    // Return the first page with an explicit count instead of nothing.
    let paths: Vec<_> = scan
        .files
        .into_iter()
        .take(usize::try_from(limit).map_err(|_| SearchError::Refused("glob limit exceeds usize"))?)
        .map(|(_, relative)| relative)
        .collect();
    let truncated = paths.len() < total;
    scan.skipped
        .sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    let mut output = serde_json::json!({"paths":paths,"complete":scan.skipped.is_empty() && !truncated,"truncated":truncated,"skipped":scan.skipped,"ignoredCount":scan.ignored});
    if truncated {
        output["totalMatches"] = total.into();
        output["hint"] = "results truncated; narrow the pattern or path, or raise limit".into();
    }
    encode(&output).map_err(|source| SearchError::Output {
        source,
        scope: Some(display_path(scope.root, scope.path)),
    })
}

pub fn grep(
    scope: &Scope<'_>,
    matcher: &regex::Regex,
    pattern: &str,
    limit: u64,
    exclusions: &[String],
) -> Result<Vec<u8>, SearchError> {
    let root = scope.root;
    let mut scan = if scope.path.is_file() {
        // An explicitly named file is searched as given; filters select within directories.
        let relative = display_path(root, scope.path);
        if relative.len() > PATH_BYTES {
            return Err(refused(PathRefusal::PathBound, &relative));
        }
        Scan {
            files: vec![(scope.path.to_path_buf(), relative)],
            ..Scan::default()
        }
    } else {
        files(scope, pattern, exclusions, true)?
    };
    let mut matches = Vec::new();
    let mut scanned = 0_u64;
    let mut rendered_bytes = 0_usize;
    let mut truncated = false;
    let mut stopped_reason = None;
    'files: for (path, relative) in std::mem::take(&mut scan.files) {
        // Revalidate before open; never follow an entry that changed into a link.
        if let Err(error) = reject_links(
            root,
            path.strip_prefix(root)
                .map_err(|_| refused(PathRefusal::GrepEscapedWorkspace, &relative))?,
        ) {
            scan.skip(&relative, &error.to_string())?;
            continue;
        }
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                scan.skip(&relative, io_reason(&error))?;
                continue;
            }
        };
        if !metadata.is_file() || is_link(&metadata) {
            scan.skip(&relative, "non-regular")?;
            continue;
        }
        let text = match search_text(root, &path, metadata.len(), &mut scanned) {
            Ok(text) => text,
            Err(reason) => {
                // Preserve already collected matches when omission details or
                // the aggregate read budget fill up. Neither is a full search.
                if scan.skip(&relative, reason).is_err() {
                    stopped_reason = Some("skipped-report-bound");
                    truncated = true;
                    break;
                }
                if reason == "scan-byte-bound" {
                    stopped_reason = Some(reason);
                    truncated = true;
                    break;
                }
                continue;
            }
        };
        for (index, line) in text.lines().enumerate() {
            if matcher.is_match(line) {
                if matches.len() as u64 >= limit {
                    truncated = true;
                    break 'files;
                }
                let mut row = serde_json::json!({"path":relative,"line":index + 1,"text":line});
                if line.len() > MATCH_TEXT_BYTES {
                    let mut cut = MATCH_TEXT_BYTES;
                    while !line.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    row["text"] = line[..cut].into();
                    row["textTruncated"] = true.into();
                }
                rendered_bytes += serde_json::to_vec(&row).map_err(output)?.len() + 1;
                // Skipped rows hold at most half the output; matches get the
                // rest less the envelope's keys, counts and hint.
                if rendered_bytes > OUTPUT_BYTES / 2 - ENVELOPE_BYTES {
                    truncated = true;
                    break 'files;
                }
                matches.push(row);
            }
        }
    }
    scan.skipped
        .sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    let mut output = serde_json::json!({"matches":matches,"complete":scan.skipped.is_empty() && !truncated,"truncated":truncated,"skipped":scan.skipped,"ignoredCount":scan.ignored,"scannedBytes":scanned});
    if let Some(reason) = stopped_reason {
        output["stoppedReason"] = reason.into();
    }
    if truncated || !scan.skipped.is_empty() {
        output["hint"] =
            "partial search; inspect skipped files, narrow path/glob or exclusions, or raise the match limit".into();
    }
    encode(&output).map_err(|source| SearchError::Output {
        source,
        scope: Some(display_path(root, scope.path)),
    })
}

/// Probe binary content before spending the aggregate budget on a whole file.
/// The probe is part of that budget, and no partial file is reported as text.
fn search_text(
    root: &Path,
    path: &Path,
    length: u64,
    scanned: &mut u64,
) -> Result<String, &'static str> {
    if length > FILE_EFFECT_MAX_BYTES {
        return Err("file-byte-bound");
    }
    let mut file = super::open_below(root, path).map_err(|error| io_reason(&error))?;
    let probe = 4096.min(SCAN_BYTES - *scanned);
    if probe == 0 {
        return Err("scan-byte-bound");
    }
    let mut bytes = Vec::new();
    let read = Read::by_ref(&mut file).take(probe).read_to_end(&mut bytes);
    *scanned += bytes.len() as u64;
    read.map_err(|error| io_reason(&error))?;
    if bytes.contains(&0)
        || std::str::from_utf8(&bytes).is_err_and(|error| error.error_len().is_some())
    {
        return Err("binary-or-non-utf8");
    }
    let before = bytes.len();
    let remaining = (FILE_EFFECT_MAX_BYTES + 1 - before as u64).min(SCAN_BYTES - *scanned);
    let read = file.take(remaining).read_to_end(&mut bytes);
    let added = (bytes.len() - before) as u64;
    *scanned += added;
    read.map_err(|error| io_reason(&error))?;
    if bytes.len() as u64 > FILE_EFFECT_MAX_BYTES {
        return Err("file-byte-bound");
    }
    if *scanned == SCAN_BYTES && added == remaining {
        return Err("scan-byte-bound");
    }
    let text = String::from_utf8(bytes).map_err(|_| "binary-or-non-utf8")?;
    if text.contains('\0') {
        return Err("binary-or-non-utf8");
    }
    Ok(text)
}

fn encode(value: &serde_json::Value) -> Result<Vec<u8>, OutputError> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > OUTPUT_BYTES {
        return Err(OutputError::Bound);
    }
    Ok(bytes)
}
