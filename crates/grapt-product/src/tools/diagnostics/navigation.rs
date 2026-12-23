//! One governed workspace tool for the language server's read-side operations.
use super::{config, document_from_bytes, process, scope, Settings};
use crate::tools::*;
use grapt_tools::diagnostics::protocol;
use grapt_tools::local::WorkspaceRead;
use serde_json::Value;

pub(in crate::tools) use grapt_extensions::tool_names::LSP_TOOL as TOOL;
pub(in crate::tools) const DESCRIPTION: &str =
    "Query an enabled workspace language server for definition, references, hover, or document symbols. Use zero-based line and UTF-16 character for the first three. Results are bounded; locations and file links outside the workspace are withheld.";

const DOCUMENT_BYTES: u64 = 512 * 1024;
const COORDINATE_MAX: u64 = i32::MAX as u64;
const MAX_SYMBOL_DEPTH: usize = 32;
const MAX_SYMBOL_NODES: usize = 4096;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(in crate::tools) enum Action {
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
    pub(in crate::tools) struct Arguments => TOOL {
        required path: NonEmptyString,
        required operation: Action,
        optional line: BoundedU64<0, COORDINATE_MAX>,
        optional character: BoundedU64<0, COORDINATE_MAX>,
    }
}

#[derive(Clone)]
pub(in crate::tools) struct Query {
    pub(in crate::tools) path: PathBuf,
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

pub(in crate::tools) fn prepare(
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
    let relative = grapt_extensions::authority_path::relative_checked(root, &path)
        .map_err(NavigationError::WorkspaceRelative)?
        .to_path_buf();
    let workspace = Arc::new(WorkspaceRead::open(root).map_err(NavigationError::WorkspaceOpen)?);
    let settings = Settings::load(root, service)?;
    let (_, entry) = server(&settings, &path)?;
    let launch = process::Launch::resolve(root, service, credentials, entry)?;
    let capability = launch.capability(protected_paths(root));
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

pub(in crate::tools) async fn run(
    pool: &process::Pool,
    root: &Path,
    service: &Path,
    credentials: &[String],
    private: Option<Arc<sandbox::PrivatePaths>>,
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
        .request(
            launch,
            operation,
            deadline,
            cancellation,
            process::Start::Authorized,
        )
        .await?;
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let omitted = filter_navigation_result(&root, private.as_deref(), method, &mut result);
        serde_json::to_vec(
            &serde_json::json!({"server":name,"result":result,"omittedLocations":omitted}),
        )
        .map_err(NavigationError::Encode)
    })
    .await
    .map_err(NavigationError::FilesystemTask)?
}

fn filter_navigation_result(
    root: &Path,
    private: Option<&sandbox::PrivatePaths>,
    method: Action,
    result: &mut Value,
) -> usize {
    let workspace = scope(root, private);
    if method == Action::Hover {
        return workspace.hover(result);
    }
    let mut omitted = 0;
    let mut visited = 0;
    match result {
        Value::Array(items) => items.retain_mut(|item| {
            let allowed = filter_item(&workspace, item, method, 0, &mut visited, &mut omitted);
            omitted += usize::from(!allowed);
            allowed
        }),
        Value::Null => {}
        item => {
            if !filter_item(&workspace, item, method, 0, &mut visited, &mut omitted) {
                *item = Value::Null;
                omitted += 1;
            }
        }
    }
    omitted
}

fn check_all_uris<F: Fn(&Path) -> bool>(
    workspace: &grapt_tools::lsp_scope::Scope<F>,
    fields: &serde_json::Map<String, Value>,
    method: Action,
) -> bool {
    let mut saw_uri = false;
    for key in ["uri", "targetUri"] {
        if let Some(value) = fields.get(key) {
            if !value.as_str().is_some_and(|uri| workspace.contains(uri)) {
                return false;
            }
            saw_uri = true;
        }
    }
    if let Some(location) = fields.get("location") {
        let valid = location
            .as_object()
            .and_then(|map| map.get("uri"))
            .and_then(Value::as_str)
            .is_some_and(|uri| workspace.contains(uri));
        if !valid {
            return false;
        }
        saw_uri = true;
    }
    if saw_uri {
        true
    } else {
        // DocumentSymbol entries describe the requested file and carry no URI.
        method == Action::Symbols
            && fields.contains_key("range")
            && !fields.contains_key("location")
    }
}

fn filter_children<F: Fn(&Path) -> bool>(
    workspace: &grapt_tools::lsp_scope::Scope<F>,
    fields: &mut serde_json::Map<String, Value>,
    depth: usize,
    visited: &mut usize,
    omitted: &mut usize,
) -> bool {
    let Some(children) = fields.get_mut("children") else {
        return true;
    };
    if children.is_null() {
        return true;
    }
    let Some(items) = children.as_array_mut() else {
        return false;
    };
    if depth >= MAX_SYMBOL_DEPTH {
        *omitted += items.len();
        items.clear();
        return true;
    }
    items.retain_mut(|child| {
        let allowed = filter_item(
            workspace,
            child,
            Action::Symbols,
            depth + 1,
            visited,
            omitted,
        );
        *omitted += usize::from(!allowed);
        allowed
    });
    true
}

fn filter_item<F: Fn(&Path) -> bool>(
    workspace: &grapt_tools::lsp_scope::Scope<F>,
    item: &mut Value,
    method: Action,
    depth: usize,
    visited: &mut usize,
    omitted: &mut usize,
) -> bool {
    if method == Action::Symbols {
        if *visited >= MAX_SYMBOL_NODES {
            return false;
        }
        *visited += 1;
    }
    let Some(fields) = item.as_object_mut() else {
        return false;
    };
    fields.remove("data");
    if !check_all_uris(workspace, fields, method) {
        return false;
    }
    if method == Action::Symbols && !filter_children(workspace, fields, depth, visited, omitted) {
        return false;
    }
    let mut rewritten = serde_json::Map::with_capacity(fields.len());
    for (mut key, mut value) in std::mem::take(fields) {
        if method == Action::Symbols && key == "children" {
            rewritten.insert(key, value);
            continue;
        }
        *omitted += workspace.redact_text(&mut key);
        *omitted += workspace.redact_strings(&mut value);
        rewritten.insert(key, value);
    }
    *fields = rewritten;
    true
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
pub(in crate::tools) enum NavigationError {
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
    WorkspaceRelative(#[source] grapt_extensions::authority_path::RelativePathError),
    #[error("LSP workspace directory could not be opened")]
    WorkspaceOpen(#[source] std::io::Error),
    #[error("{0}")]
    Read(#[from] grapt_tools::local::BoundedReadError),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::tests::private;
    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn fixture() -> Result<(Scratch, PathBuf, String, String), Box<dyn std::error::Error>> {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let base = loop {
            let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("grapt-nav-sec-{}-{seq}", std::process::id()));
            match std::fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        };
        let canonical = base.canonicalize()?;
        let root = canonical.join("workspace");
        std::fs::create_dir(&root)?;
        let inside_file = root.join("inside.rs");
        std::fs::write(&inside_file, "fn inside() {}")?;
        std::fs::create_dir(root.join("home"))?;
        std::fs::write(root.join("home/.npmrc"), "TOKEN=secret")?;
        let outside_file = canonical.join("secret.env");
        std::fs::write(&outside_file, "TOKEN=secret")?;
        let inside = url::Url::from_file_path(&inside_file)
            .map_err(|()| "inside uri")?
            .to_string();
        let outside = url::Url::from_file_path(&outside_file)
            .map_err(|()| "outside uri")?
            .to_string();
        Ok((Scratch(base), root, inside, outside))
    }

    #[test]
    fn multi_uri_payloads_check_every_uri_field_fail_closed() -> TestResult {
        let (_scratch, root, inside, outside) = fixture()?;
        let range = json!({"start":{"line":0,"character":0},"end":{"line":0,"character":1}});
        for method in [Action::Definition, Action::References, Action::Symbols] {
            let mut result = json!([
                // Benign `uri` must NOT short-circuit checking malicious `targetUri`.
                {"uri": inside, "targetUri": outside, "range": range},
                // Benign `uri` must NOT short-circuit checking malicious `location.uri`.
                {"uri": inside, "location": {"uri": outside, "range": range}},
                // Benign `targetUri` with malformed `location` fails closed.
                {"targetUri": inside, "location": {"range": range}},
                // A credential store inside the workspace is not shown either.
                {"uri": inside.replace("inside.rs", "home/.npmrc"), "range": range},
                // Clean workspace-only location with an outside file: link in text is kept and redacted.
                {"uri": inside, "range": range, "detail": format!("ref {outside}"), "data": {"secret": outside}}
            ]);
            let omitted =
                filter_navigation_result(&root, Some(&private(&root)?), method, &mut result);
            let items = result.as_array().ok_or("array result")?;
            assert_eq!(items.len(), 1, "method={method:?} items={items:?}");
            assert_eq!(items[0]["uri"], inside);
            assert!(items[0].get("data").is_none());
            assert_eq!(items[0]["detail"], "ref <outside workspace>");
            assert_eq!(omitted, 5);
        }
        Ok(())
    }

    #[test]
    fn document_symbol_children_recurse_with_containment_redaction_and_depth_bounds() -> TestResult
    {
        let (_scratch, root, inside, outside) = fixture()?;
        let range = json!({"start":{"line":0,"character":0},"end":{"line":0,"character":1}});
        let mut result = json!([{
            "name": "Outer",
            "range": range,
            "selectionRange": range,
            "children": [
                {
                    "name": "LeakingChild",
                    "range": range,
                    "uri": inside,
                    "targetUri": outside
                },
                {
                    "name": "NestedGood",
                    "detail": format!("from {outside}"),
                    "range": range,
                    "children": [
                        {
                            "name": "DeepOutside",
                            "location": {"uri": outside, "range": range},
                            "range": range
                        },
                        {
                            "name": "DeepInside",
                            "range": range
                        }
                    ]
                }
            ]
        }]);
        let omitted =
            filter_navigation_result(&root, Some(&private(&root)?), Action::Symbols, &mut result);
        let encoded = result.to_string();
        assert!(!encoded.contains("secret.env"), "{encoded}");
        assert_eq!(omitted, 3);
        let children = result[0]["children"].as_array().ok_or("outer children")?;
        assert_eq!(children.len(), 1);
        assert_eq!(children[0]["name"], "NestedGood");
        assert_eq!(children[0]["detail"], "from <outside workspace>");
        let grandchildren = children[0]["children"].as_array().ok_or("inner children")?;
        assert_eq!(grandchildren.len(), 1);
        assert_eq!(grandchildren[0]["name"], "DeepInside");

        // Depth bound drops children past MAX_SYMBOL_DEPTH fail-closed.
        let mut deep = json!({"name": "leaf", "range": range});
        for level in 0..=(MAX_SYMBOL_DEPTH + 2) {
            deep = json!({"name": format!("lvl-{level}"), "range": range, "children": [deep]});
        }
        let mut wrapped = json!([deep]);
        let deep_omitted =
            filter_navigation_result(&root, Some(&private(&root)?), Action::Symbols, &mut wrapped);
        assert!(deep_omitted >= 1, "excess symbol nesting was not bounded");
        Ok(())
    }

    #[test]
    fn top_level_and_child_object_keys_redact_outside_file_uris() -> TestResult {
        let (_scratch, root, inside, outside) = fixture()?;
        let range = json!({"start":{"line":0,"character":0},"end":{"line":0,"character":1}});
        for method in [Action::Definition, Action::References, Action::Symbols] {
            let mut r = json!([{"uri": inside, "range": range, format!("key {outside}"): "v"}]);
            assert_eq!(
                filter_navigation_result(&root, Some(&private(&root)?), method, &mut r),
                1
            );
            assert!(
                !r.to_string().contains("secret.env") && r[0]["key <outside workspace>"] == "v"
            );
        }
        let mut s = json!([{"name":"O","range":range,outside.clone():1,"children":[{"name":"C","range":range,format!("child {outside}"):2}]}]);
        assert_eq!(
            filter_navigation_result(&root, Some(&private(&root)?), Action::Symbols, &mut s),
            2
        );
        assert!(
            !s.to_string().contains("secret.env")
                && s[0]["<outside workspace>"] == 1
                && s[0]["children"][0]["child <outside workspace>"] == 2
        );
        Ok(())
    }
}
