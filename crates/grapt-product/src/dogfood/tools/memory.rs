//! Built-in `memory` tool: bounded per-workspace memory and cross-session recall.

use std::path::{Path, PathBuf};

use grapt_session::memory::{
    search_with_sessions, MemoryError, MemoryName, MemoryStore, MAX_FILE_BYTES, MAX_INDEX_LINES,
    MAX_QUERY_BYTES,
};
use grapt_types::memory::validate_query;
use serde::Deserialize;
use serde_json::json;

use super::*;

pub(super) const TOOL: &str = "memory";
pub(super) const DESCRIPTION: &str = "Project memory outside the repo and workspace session recall. Actions: list, read, write, delete, search.";

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Action {
    List,
    Read,
    Write,
    Delete,
    Search,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Arguments {
    pub(super) action: Action,
    pub(super) name: Option<String>,
    pub(super) content: Option<String>,
    pub(super) query: Option<String>,
}

impl ToolArguments for Arguments {
    const TOOL_NAME: &'static str = TOOL;

    fn provider_schema() -> String {
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["action"],
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "read", "write", "delete", "search"],
                    "description": "Memory operation: list, read, write, delete, or search."
                },
                "name": {
                    "type": ["string", "null"],
                    "minLength": 1,
                    "maxLength": 64,
                    "description": "Entry name (MEMORY or lowercase topic slug) for read, write, or delete; null otherwise."
                },
                "content": {
                    "type": ["string", "null"],
                    "maxLength": MAX_FILE_BYTES,
                    "description": "UTF-8 markdown content for write (<=16 KiB; <=200 lines for MEMORY); null otherwise."
                },
                "query": {
                    "type": ["string", "null"],
                    "minLength": 1,
                    "maxLength": MAX_QUERY_BYTES,
                    "description": "Case-insensitive search query across project memory and workspace sessions; null otherwise."
                }
            }
        })
        .to_string()
    }
}

#[derive(Debug, Clone)]
pub(super) enum Request {
    List,
    Read(MemoryName),
    Write { name: MemoryName, content: String },
    Delete(MemoryName),
    Search(String),
}

#[derive(Debug, thiserror::Error)]
pub(super) enum MemoryToolError {
    #[error("{0}")]
    Input(#[from] ToolInputError),
    #[error("{0}")]
    InvalidName(#[from] grapt_types::memory::MemoryNameError),
    #[error("{0}")]
    InvalidArguments(&'static str),
    #[error("memory file {name} exceeds the {MAX_FILE_BYTES}-byte limit ({bytes} bytes)")]
    FileTooLarge { name: String, bytes: usize },
    #[error("MEMORY.md exceeds the {MAX_INDEX_LINES}-line limit ({lines} lines)")]
    IndexTooManyLines { lines: usize },
    #[error("memory tool cannot access the session store")]
    ApplicationUnavailable,
    #[error("memory search snapshot failed: {0}")]
    Snapshot(String),
    #[error("{0}")]
    Store(#[from] MemoryError),
    #[error("memory task failed: {0}")]
    Join(#[source] tokio::task::JoinError),
    #[error("memory output encoding failed: {0}")]
    Encode(#[source] serde_json::Error),
}

pub(super) fn prepare(
    root: &Path,
    input: &BoundedToolInput,
    planning: bool,
) -> Result<PreparedEffect, PreparationError> {
    let args: Arguments = decode_tool_input(input)
        .map_err(MemoryToolError::from)
        .map_err(PreparationError::native)?;
    if planning && matches!(args.action, Action::Write | Action::Delete) {
        return Err(PreparationError::PlanMode);
    }
    let (request, action, resource) = validate_request(args).map_err(PreparationError::native)?;
    let resolved = ResolvedCapability::new(
        EffectClass::ToolInvoke,
        None,
        FilesystemAuthority::new(Vec::new(), Vec::new(), protected_paths(root)),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    );
    Ok(PreparedEffect {
        capability: CapabilityId::derive(&resolved),
        target: EffectTarget::Memory(request),
        action: action.to_owned(),
        resource,
    })
}

fn validate_request(args: Arguments) -> Result<(Request, &'static str, String), MemoryToolError> {
    match args.action {
        Action::List => {
            if args.name.is_some() || args.content.is_some() || args.query.is_some() {
                return Err(MemoryToolError::InvalidArguments(
                    "memory list does not accept name, content, or query",
                ));
            }
            Ok((Request::List, "memory.read", "project memory".to_owned()))
        }
        Action::Read => {
            if args.content.is_some() || args.query.is_some() {
                return Err(MemoryToolError::InvalidArguments(
                    "memory read accepts only name",
                ));
            }
            let raw = args.name.ok_or(MemoryToolError::InvalidArguments(
                "memory read requires name",
            ))?;
            let name = MemoryName::parse(&raw)?;
            let resource = name.as_str().to_owned();
            Ok((Request::Read(name), "memory.read", resource))
        }
        Action::Write => {
            if args.query.is_some() {
                return Err(MemoryToolError::InvalidArguments(
                    "memory write does not accept query",
                ));
            }
            let raw = args.name.ok_or(MemoryToolError::InvalidArguments(
                "memory write requires name and content",
            ))?;
            let content = args.content.ok_or(MemoryToolError::InvalidArguments(
                "memory write requires name and content",
            ))?;
            let name = MemoryName::parse(&raw)?;
            if content.len() > MAX_FILE_BYTES {
                return Err(MemoryToolError::FileTooLarge {
                    name: name.as_str().to_owned(),
                    bytes: content.len(),
                });
            }
            if name.is_index() {
                let lines = content.lines().count();
                if lines > MAX_INDEX_LINES {
                    return Err(MemoryToolError::IndexTooManyLines { lines });
                }
            }
            let resource = name.as_str().to_owned();
            Ok((Request::Write { name, content }, "memory.write", resource))
        }
        Action::Delete => {
            if args.content.is_some() || args.query.is_some() {
                return Err(MemoryToolError::InvalidArguments(
                    "memory delete accepts only name",
                ));
            }
            let raw = args.name.ok_or(MemoryToolError::InvalidArguments(
                "memory delete requires name",
            ))?;
            let name = MemoryName::parse(&raw)?;
            let resource = name.as_str().to_owned();
            Ok((Request::Delete(name), "memory.write", resource))
        }
        Action::Search => {
            if args.name.is_some() || args.content.is_some() {
                return Err(MemoryToolError::InvalidArguments(
                    "memory search accepts only query",
                ));
            }
            let raw = args.query.ok_or(MemoryToolError::InvalidArguments(
                "memory search requires query",
            ))?;
            let query = validate_query(&raw).ok_or(MemoryToolError::InvalidArguments(
                "memory search query must be nonempty and at most 256 bytes without NUL",
            ))?;
            Ok((
                Request::Search(query.to_owned()),
                "memory.read",
                "project memory".to_owned(),
            ))
        }
    }
}

pub(super) async fn run(
    service_root: PathBuf,
    workspace_root: PathBuf,
    seam: crate::dogfood::subagent::ChildSeam,
    session: SessionId,
    request: Request,
) -> Result<Vec<u8>, MemoryToolError> {
    tokio::task::spawn_blocking(move || {
        run_blocking(&service_root, &workspace_root, &seam, &session, request)
    })
    .await
    .map_err(MemoryToolError::Join)?
}

fn run_blocking(
    service_root: &Path,
    workspace_root: &Path,
    seam: &crate::dogfood::subagent::ChildSeam,
    session: &SessionId,
    request: Request,
) -> Result<Vec<u8>, MemoryToolError> {
    let store = MemoryStore::open(service_root, workspace_root)?;
    let value = match request {
        Request::List => {
            let files = store.list()?;
            json!({ "files": files })
        }
        Request::Read(name) => match store.read(&name)? {
            Some(file) => json!({
                "name": file.name,
                "exists": true,
                "bytes": file.bytes,
                "updated_ms": file.updated_ms,
                "content": file.content,
            }),
            None => json!({
                "name": name.as_str(),
                "exists": false,
            }),
        },
        Request::Write { name, content } => {
            let entry = store.write(&name, &content)?;
            json!({
                "name": entry.name,
                "bytes": entry.bytes,
                "updated_ms": entry.updated_ms,
                "written": true,
            })
        }
        Request::Delete(name) => {
            let deleted = store.delete(&name)?;
            json!({
                "name": name.as_str(),
                "deleted": deleted,
            })
        }
        Request::Search(query) => {
            let app = seam
                .get()
                .and_then(std::sync::Weak::upgrade)
                .ok_or(MemoryToolError::ApplicationUnavailable)?;
            let workspace_dir = workspace_root.to_path_buf();
            let current = session.clone();
            let result = app.read_blocking(
                move |read| {
                    let mut inbox = read.inbox();
                    search_with_sessions(
                        &store,
                        inbox.store_mut(),
                        read.app().executor.artifacts(),
                        &workspace_dir,
                        &query,
                        Some(&current),
                    )
                    .map_err(MemoryToolError::from)
                },
                MemoryToolError::Snapshot,
            )?;
            serde_json::to_value(result).map_err(MemoryToolError::Encode)?
        }
    };
    serde_json::to_vec(&value).map_err(MemoryToolError::Encode)
}
