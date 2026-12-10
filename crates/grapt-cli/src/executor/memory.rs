//! Direct bounded operations on `<service_root>/memory/<workspace-sha256>/`.

use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use grapt_types::memory::{
    extract_snippet, workspace_canonical_key, MemoryName, MAX_FILE_BYTES, MAX_SEARCH_HITS,
    MAX_SEARCH_OUTPUT_BYTES, MAX_SNIPPET_BYTES, MEMORY_INDEX_NAME,
};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{diagnostic_exit, emit, output_sink};
use crate::command::memory::{MemoryAction, MemoryCommand};
use crate::{CliLimits, ExitClass, OutputMode};

const MAX_DIR_ENTRIES: usize = 128;

#[derive(Debug, thiserror::Error)]
enum MemoryCliError {
    #[error("{0}")]
    Usage(&'static str),
    #[error("memory entry {0} was not found")]
    NotFound(String),
    #[error("memory path refused because a symlink was encountered at {0}")]
    SymlinkRefused(String),
    #[error("memory path {0} is not a regular file")]
    NotRegularFile(String),
    #[error("memory path {0} is not a directory")]
    NotDirectory(String),
    #[error("memory file {0} exceeds the {MAX_FILE_BYTES}-byte limit")]
    FileTooLarge(String),
    #[error("memory file {0} is not valid UTF-8")]
    InvalidUtf8(String),
    #[error("memory directory exceeds the bounded entry scan limit")]
    DirectoryScanLimit,
    #[error("memory I/O failed: {0}")]
    Io(#[source] io::Error),
    #[error("memory output encoding failed: {0}")]
    Encode(#[source] serde_json::Error),
}

impl MemoryCliError {
    fn exit_class(&self) -> ExitClass {
        match self {
            Self::Usage(_) => ExitClass::Usage,
            Self::NotFound(_) => ExitClass::NotFound,
            Self::Encode(_) => ExitClass::Output,
            Self::SymlinkRefused(_)
            | Self::NotRegularFile(_)
            | Self::NotDirectory(_)
            | Self::FileTooLarge(_)
            | Self::InvalidUtf8(_)
            | Self::DirectoryScanLimit
            | Self::Io(_) => ExitClass::Refused,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct Entry {
    name: String,
    bytes: usize,
    updated_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
struct SearchHit {
    source: &'static str,
    name: String,
    timestamp_ms: u64,
    snippet: String,
}

pub(super) async fn execute(command: MemoryCommand, limits: CliLimits) -> u8 {
    let result = tokio::task::spawn_blocking(move || run(command)).await;
    match result {
        Ok(Ok(output)) => {
            if emit(output, false, limits).await.is_err() {
                ExitClass::Output.code()
            } else {
                ExitClass::Success.code()
            }
        }
        Ok(Err(error)) => {
            let class = error.exit_class();
            if emit(format!("grapt: {error}"), true, limits).await.is_err() {
                ExitClass::Output.code()
            } else {
                class.code()
            }
        }
        Err(error) => diagnostic_exit(
            &mut output_sink(OutputMode::Text, limits),
            ExitClass::Refused,
            &error,
        ),
    }
}

fn run(command: MemoryCommand) -> Result<String, MemoryCliError> {
    let workspace = resolve_workspace(command.project)?;
    let service_root = resolve_service_root(command.service)?;
    let bucket = workspace_bucket(&workspace)?;
    let memory_root = service_root.join("memory");
    let bucket_dir = memory_root.join(&bucket);

    match command.action {
        MemoryAction::List => {
            run_list(&workspace, &bucket, &memory_root, &bucket_dir, command.json)
        }
        MemoryAction::Show(name) => run_show(&memory_root, &bucket_dir, &name, command.json),
        MemoryAction::Search(query) => run_search(&memory_root, &bucket_dir, &query, command.json),
        MemoryAction::ClearOne(name) => {
            run_clear_one(&memory_root, &bucket_dir, &name, command.json)
        }
        MemoryAction::ClearAll => run_clear_all(&memory_root, &bucket_dir, command.json),
    }
}

fn resolve_workspace(project: Option<PathBuf>) -> Result<PathBuf, MemoryCliError> {
    let raw = match project {
        Some(path) => path,
        None => std::env::current_dir()
            .map_err(|_| MemoryCliError::Usage("workspace directory is unavailable"))?,
    };
    fs::canonicalize(raw)
        .map_err(|_| MemoryCliError::Usage("workspace directory cannot be resolved"))
}

fn resolve_service_root(service: Option<PathBuf>) -> Result<PathBuf, MemoryCliError> {
    let root = service
        .or_else(|| crate::command::terminal::user_profile(|name| std::env::var_os(name)))
        .ok_or(MemoryCliError::Usage(
            "memory management requires a service root or user profile",
        ))?;
    if root.is_absolute() {
        Ok(root)
    } else {
        Ok(std::env::current_dir()
            .map_err(|_| MemoryCliError::Usage("service root path is unavailable"))?
            .join(root))
    }
}

fn workspace_bucket(canonical: &Path) -> Result<String, MemoryCliError> {
    let text = canonical
        .to_str()
        .ok_or(MemoryCliError::Usage("workspace path is not valid UTF-8"))?;
    let key = workspace_canonical_key(text);
    let digest: [u8; 32] = Sha256::digest(key.as_bytes()).into();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

fn run_list(
    workspace: &Path,
    bucket: &str,
    memory_root: &Path,
    bucket_dir: &Path,
    as_json: bool,
) -> Result<String, MemoryCliError> {
    let files = list_entries(memory_root, bucket_dir)?;
    if as_json {
        return serde_json::to_string(&json!({
            "workspace": workspace.display().to_string(),
            "bucket": bucket,
            "files": files,
        }))
        .map_err(MemoryCliError::Encode);
    }
    if files.is_empty() {
        return Ok("no project memory entries".to_owned());
    }
    let mut out = String::new();
    for (idx, entry) in files.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let _ = write!(out, "{}\t{} bytes", entry.name, entry.bytes);
    }
    Ok(out)
}

fn run_show(
    memory_root: &Path,
    bucket_dir: &Path,
    name: &MemoryName,
    as_json: bool,
) -> Result<String, MemoryCliError> {
    let Some((entry, content)) = read_entry(memory_root, bucket_dir, name)? else {
        return Err(MemoryCliError::NotFound(name.as_str().to_owned()));
    };
    if as_json {
        return serde_json::to_string(&json!({
            "name": entry.name,
            "bytes": entry.bytes,
            "updated_ms": entry.updated_ms,
            "content": content,
        }))
        .map_err(MemoryCliError::Encode);
    }
    Ok(content.trim_end_matches(['\r', '\n']).to_owned())
}

fn run_search(
    memory_root: &Path,
    bucket_dir: &Path,
    query: &str,
    as_json: bool,
) -> Result<String, MemoryCliError> {
    let files = list_entries(memory_root, bucket_dir)?;
    let lowered = query.to_lowercase();
    let mut hits = Vec::new();
    let mut bytes_used = 128usize.saturating_add(query.len());
    let mut truncated = false;
    for entry in files {
        let Ok(name) = MemoryName::parse(&entry.name) else {
            continue;
        };
        let Some((meta, content)) = read_entry(memory_root, bucket_dir, &name)? else {
            continue;
        };
        let snippet = extract_snippet(&content, query, MAX_SNIPPET_BYTES).or_else(|| {
            meta.name
                .to_lowercase()
                .contains(&lowered)
                .then(|| first_line_preview(&content))
        });
        let Some(snippet) = snippet else {
            continue;
        };
        if hits.len() >= MAX_SEARCH_HITS {
            truncated = true;
            break;
        }
        let hit = SearchHit {
            source: "memory",
            name: meta.name,
            timestamp_ms: meta.updated_ms,
            snippet,
        };
        let size = serde_json::to_vec(&hit).map_or(MAX_SEARCH_OUTPUT_BYTES, |buf| buf.len() + 2);
        if bytes_used.saturating_add(size) > MAX_SEARCH_OUTPUT_BYTES {
            truncated = true;
            break;
        }
        bytes_used = bytes_used.saturating_add(size);
        hits.push(hit);
    }
    if as_json {
        return serde_json::to_string(&json!({
            "query": query,
            "truncated": truncated,
            "hits": hits,
        }))
        .map_err(MemoryCliError::Encode);
    }
    if hits.is_empty() {
        return Ok("no matches".to_owned());
    }
    let mut out = String::new();
    for (idx, hit) in hits.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let _ = write!(out, "{}: {}", hit.name, hit.snippet);
    }
    Ok(out)
}

fn run_clear_one(
    memory_root: &Path,
    bucket_dir: &Path,
    name: &MemoryName,
    as_json: bool,
) -> Result<String, MemoryCliError> {
    let deleted = delete_entry(memory_root, bucket_dir, name)?;
    if as_json {
        return serde_json::to_string(&json!({
            "name": name.as_str(),
            "deleted": deleted,
        }))
        .map_err(MemoryCliError::Encode);
    }
    if deleted {
        Ok(format!("deleted {}", name.as_str()))
    } else {
        Ok(format!("memory entry {} was already absent", name.as_str()))
    }
}

fn run_clear_all(
    memory_root: &Path,
    bucket_dir: &Path,
    as_json: bool,
) -> Result<String, MemoryCliError> {
    let files = list_entries(memory_root, bucket_dir)?;
    let mut cleared = 0usize;
    for entry in files {
        let Ok(name) = MemoryName::parse(&entry.name) else {
            continue;
        };
        if delete_entry(memory_root, bucket_dir, &name)? {
            cleared = cleared.saturating_add(1);
        }
    }
    if as_json {
        return serde_json::to_string(&json!({
            "cleared": cleared,
            "all": true,
        }))
        .map_err(MemoryCliError::Encode);
    }
    Ok(format!("cleared {cleared} memory entries"))
}

fn verify_dirs(memory_root: &Path, bucket_dir: &Path) -> Result<bool, MemoryCliError> {
    if !verify_dir_if_present(memory_root)? {
        return Ok(false);
    }
    verify_dir_if_present(bucket_dir)
}

fn verify_dir_if_present(path: &Path) -> Result<bool, MemoryCliError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(MemoryCliError::SymlinkRefused(path.display().to_string()));
            }
            if !meta.file_type().is_dir() {
                return Err(MemoryCliError::NotDirectory(path.display().to_string()));
            }
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(MemoryCliError::Io(error)),
    }
}

fn list_entries(memory_root: &Path, bucket_dir: &Path) -> Result<Vec<Entry>, MemoryCliError> {
    if !verify_dirs(memory_root, bucket_dir)? {
        return Ok(Vec::new());
    }
    let mut entries = Vec::new();
    for (seen, item) in fs::read_dir(bucket_dir)
        .map_err(MemoryCliError::Io)?
        .enumerate()
    {
        if seen >= MAX_DIR_ENTRIES {
            return Err(MemoryCliError::DirectoryScanLimit);
        }
        let item = item.map_err(MemoryCliError::Io)?;
        let file_name = item.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if name_str.starts_with(".tmp-") || !name_str.ends_with(".md") {
            continue;
        }
        let path = bucket_dir.join(name_str);
        let meta = fs::symlink_metadata(&path).map_err(MemoryCliError::Io)?;
        if meta.file_type().is_symlink() {
            return Err(MemoryCliError::SymlinkRefused(path.display().to_string()));
        }
        if !meta.file_type().is_file() {
            return Err(MemoryCliError::NotRegularFile(path.display().to_string()));
        }
        let Ok(parsed) = MemoryName::parse_file_name(name_str) else {
            continue;
        };
        entries.push(Entry {
            name: parsed.as_str().to_owned(),
            bytes: usize::try_from(meta.len()).unwrap_or(usize::MAX),
            updated_ms: modified_ms(&meta),
        });
    }
    entries.sort_by(|a, b| sort_key(&a.name).cmp(&sort_key(&b.name)));
    Ok(entries)
}

fn read_entry(
    memory_root: &Path,
    bucket_dir: &Path,
    name: &MemoryName,
) -> Result<Option<(Entry, String)>, MemoryCliError> {
    if !verify_dirs(memory_root, bucket_dir)? {
        return Ok(None);
    }
    let path = bucket_dir.join(name.file_name());
    let Some(file) = open_read_nofollow(&path)? else {
        return Ok(None);
    };
    let meta = file.metadata().map_err(MemoryCliError::Io)?;
    if !meta.is_file() {
        return Err(MemoryCliError::NotRegularFile(path.display().to_string()));
    }
    let mut bytes = Vec::new();
    file.take((MAX_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(MemoryCliError::Io)?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(MemoryCliError::FileTooLarge(name.as_str().to_owned()));
    }
    let len = bytes.len();
    let content = String::from_utf8(bytes)
        .map_err(|_| MemoryCliError::InvalidUtf8(name.as_str().to_owned()))?;
    Ok(Some((
        Entry {
            name: name.as_str().to_owned(),
            bytes: len,
            updated_ms: modified_ms(&meta),
        },
        content,
    )))
}

fn delete_entry(
    memory_root: &Path,
    bucket_dir: &Path,
    name: &MemoryName,
) -> Result<bool, MemoryCliError> {
    if !verify_dirs(memory_root, bucket_dir)? {
        return Ok(false);
    }
    let target = bucket_dir.join(name.file_name());
    match fs::symlink_metadata(&target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(MemoryCliError::SymlinkRefused(target.display().to_string()));
            }
            if !meta.file_type().is_file() {
                return Err(MemoryCliError::NotRegularFile(target.display().to_string()));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(MemoryCliError::Io(error)),
    }
    match fs::remove_file(&target) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(MemoryCliError::Io(error)),
    }
}

fn open_read_nofollow(path: &Path) -> Result<Option<File>, MemoryCliError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(MemoryCliError::SymlinkRefused(path.display().to_string()));
            }
            if !meta.file_type().is_file() {
                return Err(MemoryCliError::NotRegularFile(path.display().to_string()));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(MemoryCliError::Io(error)),
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    match options.open(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            Err(MemoryCliError::SymlinkRefused(path.display().to_string()))
        }
        Err(error) => Err(MemoryCliError::Io(error)),
    }
}

fn modified_ms(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}

fn sort_key(name: &str) -> (u8, &str) {
    if name == MEMORY_INDEX_NAME {
        (0, name)
    } else {
        (1, name)
    }
}

fn first_line_preview(content: &str) -> String {
    let first = content
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim();
    let mut end = first.len().min(MAX_SNIPPET_BYTES);
    while end > 0 && !first.is_char_boundary(end) {
        end -= 1;
    }
    first[..end].to_owned()
}
