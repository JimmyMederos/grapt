//! Direct bounded operations on `<service_root>/memory/<workspace-sha256>/`
//! backed by the shared `grapt_service::memory::MemoryStore`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use grapt_service::memory::{MemoryError, MemoryName, MemoryStore};
use serde_json::json;

use super::{diagnostic_exit, emit, output_sink, Host};
use crate::command::memory::{MemoryAction, MemoryCommand};
use crate::command::terminal::{default_profile, user_profile};
use crate::{CliLimits, ExitClass, OutputMode};

#[derive(Debug, thiserror::Error)]
enum MemoryCliError {
    #[error("{0}")]
    Usage(&'static str),
    #[error("{0}")]
    Profile(String),
    #[error("memory entry {0} was not found")]
    NotFound(String),
    #[error("{0}")]
    Store(#[from] MemoryError),
    #[error("memory output encoding failed: {0}")]
    Encode(#[source] serde_json::Error),
}

impl MemoryCliError {
    fn exit_class(&self) -> ExitClass {
        match self {
            Self::Usage(_) => ExitClass::Usage,
            Self::NotFound(_) => ExitClass::NotFound,
            Self::Encode(_) => ExitClass::Output,
            Self::Profile(_) => ExitClass::Refused,
            Self::Store(MemoryError::InvalidName(_) | MemoryError::InvalidQuery) => {
                ExitClass::Usage
            }
            Self::Store(_) => ExitClass::Refused,
        }
    }
}

pub(super) async fn execute(command: MemoryCommand, limits: CliLimits, host: Host) -> u8 {
    let result = tokio::task::spawn_blocking(move || run(command, &host)).await;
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

fn run(command: MemoryCommand, host: &Host) -> Result<String, MemoryCliError> {
    let current = std::env::current_dir()
        .map_err(|_| MemoryCliError::Usage("workspace directory is unavailable"))?;
    let repository = match command.project {
        Some(path) if path.is_absolute() => path,
        Some(path) => current.join(path),
        None => current.clone(),
    };
    let service_root = resolve_service_root(command.service, &repository, &current, host)?;
    let store = MemoryStore::open(&service_root, &repository)?;

    match command.action {
        MemoryAction::List => run_list(&store, &service_root, command.json),
        MemoryAction::Show(name) => run_show(&store, &service_root, &name, command.json),
        MemoryAction::Search(query) => run_search(&store, &service_root, &query, command.json),
        MemoryAction::ClearOne(name) => run_clear_one(&store, &service_root, &name, command.json),
        MemoryAction::ClearAll => run_clear_all(&store, &service_root, command.json),
    }
}

fn resolve_service_root(
    service: Option<PathBuf>,
    repository: &Path,
    current: &Path,
    host: &Host,
) -> Result<PathBuf, MemoryCliError> {
    if let Some(root) = service {
        return Ok(if root.is_absolute() {
            root
        } else {
            current.join(root)
        });
    }
    let user = user_profile(|name| std::env::var_os(name));
    let (profile, _source) = default_profile(repository, user, &|path| host.placeholder(path))
        .map_err(|error| MemoryCliError::Profile(error.to_string()))?;
    Ok(profile)
}

fn run_list(
    store: &MemoryStore,
    service_root: &Path,
    as_json: bool,
) -> Result<String, MemoryCliError> {
    let files = store.list()?;
    if as_json {
        return serde_json::to_string(&json!({
            "service_root": service_root.display().to_string(),
            "workspace": store.workspace_root().display().to_string(),
            "bucket": store.bucket_id(),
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
    store: &MemoryStore,
    service_root: &Path,
    name: &MemoryName,
    as_json: bool,
) -> Result<String, MemoryCliError> {
    let Some(file) = store.read(name)? else {
        return Err(MemoryCliError::NotFound(name.as_str().to_owned()));
    };
    if as_json {
        return serde_json::to_string(&json!({
            "service_root": service_root.display().to_string(),
            "name": file.name,
            "bytes": file.bytes,
            "updated_ms": file.updated_ms,
            "content": file.content,
        }))
        .map_err(MemoryCliError::Encode);
    }
    Ok(file.content.trim_end_matches(['\r', '\n']).to_owned())
}

fn run_search(
    store: &MemoryStore,
    service_root: &Path,
    query: &str,
    as_json: bool,
) -> Result<String, MemoryCliError> {
    let result = store.search(query)?;
    if as_json {
        return serde_json::to_string(&json!({
            "service_root": service_root.display().to_string(),
            "query": result.query,
            "truncated": result.truncated,
            "skipped_sources": result.skipped_sources,
            "hits": result.hits,
        }))
        .map_err(MemoryCliError::Encode);
    }
    if result.hits.is_empty() {
        return Ok("no matches".to_owned());
    }
    let mut out = String::new();
    for (idx, hit) in result.hits.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let name = hit.name.as_deref().unwrap_or("memory");
        let _ = write!(out, "{name}: {}", hit.snippet);
    }
    Ok(out)
}

fn run_clear_one(
    store: &MemoryStore,
    service_root: &Path,
    name: &MemoryName,
    as_json: bool,
) -> Result<String, MemoryCliError> {
    let deleted = store.delete(name)?;
    if as_json {
        return serde_json::to_string(&json!({
            "service_root": service_root.display().to_string(),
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
    store: &MemoryStore,
    service_root: &Path,
    as_json: bool,
) -> Result<String, MemoryCliError> {
    let cleared = store.clear_all()?;
    if as_json {
        return serde_json::to_string(&json!({
            "service_root": service_root.display().to_string(),
            "cleared": cleared,
            "all": true,
        }))
        .map_err(MemoryCliError::Encode);
    }
    Ok(format!("cleared {cleared} memory entries"))
}
