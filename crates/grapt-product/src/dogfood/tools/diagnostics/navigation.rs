//! One governed workspace tool for the language server's read-side operations.
use super::{config, document_from_bytes, process, protocol, Settings};
use crate::dogfood::tools::*;
use crate::tools_local::filesystem::WorkspaceRead;
use serde_json::Value;

pub(in crate::dogfood::tools) const TOOL: &str = "lsp";
pub(in crate::dogfood::tools) const DESCRIPTION: &str =
    "Query an enabled workspace language server for definition, references, hover, or document symbols. Use zero-based line and UTF-16 character for the first three. Results are bounded and exclude locations outside the workspace.";

const DOCUMENT_BYTES: u64 = 512 * 1024;
const COORDINATE_MAX: u64 = i32::MAX as u64;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(in crate::dogfood::tools) enum Action {
    Definition,
    References,
    Hover,
    Symbols,
}

impl ProviderFieldSchema for Action {
    fn provider_schema() -> Value {
        serde_json::json!({"type":"string","enum":["definition","references","hover","symbols"]})
    }
}

impl Action {
    fn method(self) -> &'static str {
        match self {
            Self::Definition => "textDocument/definition",
            Self::References => "textDocument/references",
            Self::Hover => "textDocument/hover",
            Self::Symbols => "textDocument/documentSymbol",
        }
    }
}

tool_arguments! {
    pub(in crate::dogfood::tools) struct Arguments => TOOL {
        required path: NonEmptyString,
        required operation: Action,
        optional line: BoundedU64<0, COORDINATE_MAX>,
        optional character: BoundedU64<0, COORDINATE_MAX>,
    }
}

#[derive(Clone)]
pub(in crate::dogfood::tools) struct Query {
    path: PathBuf,
    relative: PathBuf,
    workspace: Arc<WorkspaceRead>,
    operation: Action,
    position: Option<(u64, u64)>,
    launch: process::Launch,
}

impl std::fmt::Debug for Query {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LspQuery")
            .field("path", &self.path)
            .field("operation", &self.operation)
            .finish_non_exhaustive()
    }
}

fn server<'a>(
    settings: &'a Settings,
    path: &Path,
) -> Result<(&'a config::Name, &'a config::Entry), NavigationError> {
    settings
        .0
        .iter()
        .find(|(_, entry)| !entry.disabled && super::matches(path, entry))
        .ok_or(NavigationError::NoServer)
}

pub(in crate::dogfood::tools) fn prepare(
    root: &Path,
    service: &Path,
    credentials: &[String],
    input: &BoundedToolInput,
) -> Result<PreparedEffect, NavigationError> {
    let args: Arguments = decode_tool_input(input)?;
    let position = match (args.operation, args.line, args.character) {
        (Action::Symbols, None, None) => None,
        (Action::Definition | Action::References | Action::Hover, Some(line), Some(character)) => {
            Some((line.get(), character.get()))
        }
        _ => return Err(NavigationError::PositionArguments),
    };
    let path = paths::resolve_existing_typed(root, args.path.as_str(), false)?;
    let relative = crate::dogfood::authority_path::relative_checked(root, &path)
        .map_err(NavigationError::WorkspaceRelative)?
        .to_path_buf();
    let workspace = Arc::new(WorkspaceRead::open(root).map_err(NavigationError::WorkspaceOpen)?);
    let settings = Settings::load(root, service)?;
    let (_, entry) = server(&settings, &path)?;
    let launch = process::Launch::resolve(root, service, credentials, entry)?;
    let root_resource = path_text(root);
    let capability = CapabilityId::derive(&ResolvedCapability::new(
        EffectClass::ProcessSpawn,
        Some(launch.program_identity()),
        FilesystemAuthority::new(
            vec![PathIdentity::canonical(root_resource)],
            Vec::new(),
            protected_paths(root),
        ),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    ));
    let resource = path_text(&path);
    Ok(PreparedEffect {
        target: EffectTarget::Lsp(Query {
            path,
            relative,
            workspace,
            operation: args.operation,
            position,
            launch,
        }),
        capability,
        action: TOOL.into(),
        resource,
    })
}

pub(in crate::dogfood::tools) async fn run(
    pool: &process::Pool,
    root: &Path,
    service: &Path,
    credentials: &[String],
    query: Query,
    cancellation: &ToolCancellation,
) -> Result<Vec<u8>, NavigationError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let check_root = root.to_path_buf();
    let service = service.to_path_buf();
    let credentials = credentials.to_vec();
    let (name, operation, launch, method) = tokio::task::spawn_blocking(move || {
        if !query
            .workspace
            .still_at(&check_root)
            .map_err(NavigationError::WorkspaceOpen)?
        {
            return Err(NavigationError::AuthorityChanged);
        }
        let settings = Settings::load(&check_root, &service)?;
        let (name, entry) = server(&settings, &query.path)?;
        let launch = process::Launch::resolve(&check_root, &service, &credentials, entry)?;
        if launch != query.launch {
            return Err(NavigationError::AuthorityChanged);
        }
        let bytes = query.workspace.read(&query.relative, DOCUMENT_BYTES)?;
        let source = document_from_bytes(&check_root, &query.relative, &bytes, entry)?;
        if let Some((line, character)) = query.position {
            if !position_in_document(&source.text, line, character) {
                return Err(NavigationError::PositionOutsideDocument);
            }
        }
        let operation = protocol::Operation::Navigation {
            document: source,
            method: query.operation.method(),
            position: query.position,
        };
        Ok((name.as_str().to_owned(), operation, launch, query.operation))
    })
    .await
    .map_err(NavigationError::FilesystemTask)??;
    let mut result = pool
        .request(launch, operation, deadline, cancellation)
        .await?;
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut omitted = 0;
        if method != Action::Hover {
            match &mut result {
                Value::Array(items) => items.retain(|item| {
                    let allowed = workspace_location(&root, item, method);
                    omitted += usize::from(!allowed);
                    allowed
                }),
                Value::Null => {}
                item if workspace_location(&root, item, method) => {}
                item => {
                    *item = Value::Null;
                    omitted = 1;
                }
            }
        }
        serde_json::to_vec(
            &serde_json::json!({"server":name,"result":result,"omittedLocations":omitted}),
        )
        .map_err(NavigationError::Encode)
    })
    .await
    .map_err(NavigationError::FilesystemTask)?
}

fn workspace_location(root: &Path, item: &Value, method: Action) -> bool {
    let uri = item
        .get("uri")
        .or_else(|| item.get("targetUri"))
        .or_else(|| item.pointer("/location/uri"));
    let Some(uri) = uri else {
        // DocumentSymbol entries describe the requested file and have no URI.
        return method == Action::Symbols
            && item.get("range").is_some()
            && item.get("location").is_none();
    };
    let Some(path) = uri
        .as_str()
        .and_then(|uri| url::Url::parse(uri).ok())
        .and_then(|uri| uri.to_file_path().ok())
    else {
        return false;
    };
    path.to_str()
        .is_some_and(|path| paths::resolve_existing_typed(root, path, false).is_ok())
}

fn position_in_document(text: &str, line: u64, character: u64) -> bool {
    let Some(line) = text.split('\n').nth(line as usize) else {
        return false;
    };
    let line = line.strip_suffix('\r').unwrap_or(line);
    std::iter::once(0)
        .chain(line.chars().scan(0, |count, ch| {
            *count += ch.len_utf16() as u64;
            Some(*count)
        }))
        .take_while(|offset| *offset <= character)
        .any(|offset| offset == character)
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood::tools) enum NavigationError {
    #[error("no enabled language server matches this path; configure one in user settings")]
    NoServer,
    #[error(
        "definition, references and hover require line and character; symbols uses only the file"
    )]
    PositionArguments,
    #[error("LSP position is outside the document or splits a UTF-16 character")]
    PositionOutsideDocument,
    #[error("LSP path or server configuration changed after authorization; request it again")]
    AuthorityChanged,
    #[error("{0}")]
    Input(#[from] ToolInputError),
    #[error("{0}")]
    Resolve(#[from] paths::ResolveError),
    #[error("{0}")]
    WorkspaceRelative(#[source] crate::dogfood::authority_path::RelativePathError),
    #[error("LSP workspace directory could not be opened")]
    WorkspaceOpen(#[source] std::io::Error),
    #[error("{0}")]
    Read(#[from] crate::tools_local::filesystem::BoundedReadError),
    #[error("{0}")]
    Settings(#[from] config::SettingsError),
    #[error("{0}")]
    Document(#[from] super::ObservationError),
    #[error("{0}")]
    Process(#[from] process::ProcessError),
    #[error("LSP filesystem task failed")]
    FilesystemTask(#[source] tokio::task::JoinError),
    #[error("could not encode LSP navigation result")]
    Encode(#[source] serde_json::Error),
}
