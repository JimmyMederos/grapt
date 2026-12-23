//! Bounded diagnostic observations of published bytes, after edit receipts commit.
pub(super) mod navigation;
use grapt_extensions::tool_config::diagnostics as config;
mod process;
use super::*;
pub(super) use config::Settings;
use grapt_tools::diagnostics::{Document, Version};
use grapt_tools::local::WorkspaceRead;
pub(super) use process::Pool;
pub(crate) use process::ShutdownError;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI32, Ordering};

// Versions are process-local observations, not durable edit or checkpoint identities.
static VERSION: AtomicI32 = AtomicI32::new(0);

/// What a language server may show the agent: existing files inside `root`
/// once links resolve, except the private ones among them.
fn scope<'a>(
    root: &'a Path,
    private: Option<&'a sandbox::PrivatePaths>,
) -> grapt_tools::lsp_scope::Scope<impl Fn(&Path) -> bool + 'a> {
    grapt_tools::lsp_scope::Scope::new(move |path: &Path| {
        path.to_str()
            .and_then(|path| crate::tools::paths::resolve_existing_typed(root, path, false).ok())
            .is_some_and(|path| private.is_some_and(|private| private.classify(&path).is_none()))
    })
}

pub(super) struct Context<'a> {
    pub root: &'a Path,
    pub service: &'a Path,
    pub credentials: &'a [String],
    pub settings: Result<Settings, config::SettingsError>,
    pub cancellation: &'a ToolCancellation,
    pub pool: &'a Pool,
    pub consent: &'a Consent,
    pub private: Option<Arc<sandbox::PrivatePaths>>,
}

/// Whether an edit's diagnostics may start a language server. Nobody is
/// asked after an edit, so only a policy that allows the `lsp` action
/// outright starts one; one that asks reuses a server an approved `lsp` call
/// started; one that denies any document, or an agent without the tool,
/// asks no server about it at all.
#[derive(Debug, Clone)]
pub(super) struct Consent(pub(super) crate::permission_preset::ResolvedPolicy);

impl Consent {
    fn start(
        &self,
        root: &Path,
        documents: &[Document],
    ) -> Result<process::Start, process::ProcessError> {
        use grapt_permission::preset::Effect;
        let policy = &self.0;
        if !policy.permits_agent_tool(navigation::TOOL) {
            return Err(process::ProcessError::Denied);
        }
        let effects = documents.iter().map(|document| {
            let resource = path_text(&root.join(&document.path));
            let checks = [grapt_permission::PermissionConsequence {
                action: navigation::TOOL.into(),
                resource: resource.clone(),
            }];
            grapt_permission::preset::decide(
                navigation::TOOL,
                &[&resource],
                &policy.layers(None, &checks),
            )
            .effect
        });
        match effects.max().unwrap_or(Effect::Ask) {
            Effect::Allow => Ok(process::Start::Authorized),
            Effect::Ask => Ok(process::Start::RunningOnly),
            Effect::Deny => Err(process::ProcessError::Denied),
        }
    }
}

pub(super) struct Images(Vec<(PathBuf, Vec<u8>)>, usize);
impl Images {
    pub(super) fn published(
        planned: &coding::patch::PlannedSteps,
        formatted: &BTreeMap<PathBuf, Vec<u8>>,
        settings: &Result<Settings, config::SettingsError>,
    ) -> Self {
        let mut images = Vec::new();
        let mut omitted = 0;
        let mut budget = 4 * 1024 * 1024;
        let Ok(settings) = settings else {
            return Self(images, omitted);
        };
        for (path, content) in planned.postimages(usize::MAX, &[]) {
            if !settings
                .0
                .values()
                .any(|entry| !entry.disabled && matches(path, entry))
            {
                continue;
            }
            let Some(content) = formatted.get(path).map(Vec::as_slice).or(content) else {
                continue;
            };
            if images.len() == 32 || content.len() > budget {
                omitted += 1;
            } else {
                budget -= content.len();
                images.push((path.to_path_buf(), content.to_vec()));
            }
        }
        Self(images, omitted)
    }
}

type PreparedDocument = Result<Document, (PathBuf, ObservationError)>;

struct VerifiedObservation {
    path: PathBuf,
    output: Value,
    checked: Result<(), ObservationError>,
}

/// Build and verify observations on blocking threads, outside the server exchange.
async fn collect_documents(
    root: &Path,
    candidates: Vec<(PathBuf, Vec<u8>)>,
    entry: &config::Entry,
) -> Result<Vec<PreparedDocument>, ObservationError> {
    let root = root.to_path_buf();
    let configuration = entry.clone();
    tokio::task::spawn_blocking(move || {
        candidates
            .into_iter()
            .map(|(path, bytes)| {
                document(&root, &path, &bytes, &configuration).map_err(|error| (path, error))
            })
            .collect()
    })
    .await
    .map_err(ObservationError::ReadTask)
}

impl Context<'_> {
    async fn verify_observations(
        &self,
        documents: Vec<Document>,
        results: Vec<Value>,
    ) -> Result<Vec<VerifiedObservation>, ObservationError> {
        let root = self.root.to_path_buf();
        let private = self.private.clone();
        tokio::task::spawn_blocking(move || {
            documents
                .into_iter()
                .zip(results)
                .map(|(document, mut result)| {
                    let checked = verify(&root, &document.path, document.text.as_bytes());
                    scope(&root, private.as_deref()).observation(&mut result);
                    VerifiedObservation {
                        path: document.path,
                        output: result,
                        checked,
                    }
                })
                .collect()
        })
        .await
        .map_err(ObservationError::ReadTask)
    }

    pub(super) async fn annotate(self, mut output: Vec<u8>, images: Images) -> Vec<u8> {
        let feedback = self.observe(images).await;
        if feedback.is_empty() {
            return output;
        }
        let annotate = || -> Result<Vec<u8>, ObservationError> {
            let mut result: Value =
                serde_json::from_slice(&output).map_err(ObservationError::Json)?;
            result
                .as_object_mut()
                .ok_or(ObservationError::ResultNotObject)?
                .insert("diagnostics".into(), feedback.into());
            serde_json::to_vec(&result).map_err(ObservationError::Json)
        };
        match annotate() {
            Ok(result) => result,
            Err(reason) => {
                output.extend_from_slice(format!("\nDiagnostics annotation unavailable after the completed edit: {reason}; do not retry the edit for diagnostics").as_bytes());
                output
            }
        }
    }

    async fn observe(&self, images: Images) -> Vec<Value> {
        let mut feedback = Vec::new();
        let settings = match &self.settings {
            Ok(settings) => settings,
            Err(reason) => {
                return vec![json!({"status":"unavailable","reason":reason.to_string()})]
            }
        };
        if settings.0.is_empty() {
            return feedback;
        }
        if images.1 != 0 {
            feedback.push(json!({"status":"unavailable","omittedFiles":images.1,"reason":"diagnostics exceed the 32-file/4-MiB call bound"}));
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut attempts = 0;
        let mut budget = 64 * 1024;
        for (name, entry) in &settings.0 {
            if entry.disabled {
                continue;
            }
            let candidates: Vec<_> = images
                .0
                .iter()
                .filter(|(path, _)| matches(path, entry))
                .cloned()
                .collect();
            if candidates.is_empty() {
                continue;
            }
            let prepared = collect_documents(self.root, candidates, entry).await;
            let mut documents = Vec::new();
            match prepared {
                Ok(prepared) => for document in prepared {
                    match document {
                        Ok(document) => documents.push(document),
                        Err((path, reason)) => feedback.push(json!({"path":path,"server":name.as_str(),"status":"unavailable","reason":reason.to_string()})),
                    }
                },
                Err(reason) => feedback.push(json!({"server":name.as_str(),"status":"unavailable","reason":reason.to_string()})),
            }
            if documents.is_empty() {
                continue;
            }
            let results = if attempts == 4 || tokio::time::Instant::now() >= deadline {
                Err(process::ProcessError::ServerBudget)
            } else {
                attempts += 1;
                let server_deadline =
                    deadline.min(tokio::time::Instant::now() + Duration::from_secs(8));
                process::collect(self, entry, &documents, server_deadline).await
            };
            match results {
                Ok(results) => {
                    let verified = self.verify_observations(documents, results).await;
                    let verified = match verified {
                        Ok(verified) => verified,
                        Err(reason) => {
                            feedback.push(json!({"server":name.as_str(),"status":"unavailable","reason":reason.to_string()}));
                            continue;
                        }
                    };
                    for VerifiedObservation {
                        path,
                        output: mut result,
                        checked,
                    } in verified
                    {
                        result["server"] = name.as_str().into();
                        if let Err(reason) = checked {
                            result = json!({"path":path,"server":name.as_str(),"status":"unavailable","reason":reason.to_string()});
                        }
                        let size = result.to_string().len();
                        if size > budget {
                            feedback.push(json!({"path":path,"server":name.as_str(),"status":"unavailable","reason":"diagnostic feedback exceeds the 64-KiB call bound"}));
                        } else {
                            budget -= size;
                            feedback.push(result);
                        }
                    }
                }
                Err(reason) => {
                    for document in documents {
                        feedback.push(json!({"path":document.path,"server":name.as_str(),"status":"unavailable","reason":reason.to_string()}));
                    }
                }
            }
        }
        if feedback
            .iter()
            .map(|item| item.to_string().len())
            .sum::<usize>()
            > 64 * 1024
        {
            return vec![
                json!({"status":"unavailable","omittedResults":feedback.len(),"reason":"diagnostic feedback exceeds the 64-KiB call bound"}),
            ];
        }
        feedback
    }
}

fn matches(path: &Path, entry: &config::Entry) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|file| entry.extensions.iter().any(|suffix| file.ends_with(suffix)))
}

fn document(
    root: &Path,
    path: &Path,
    bytes: &[u8],
    entry: &config::Entry,
) -> Result<Document, ObservationError> {
    verify(root, path, bytes)?;
    document_from_bytes(root, path, bytes, entry)
}

fn document_from_bytes(
    root: &Path,
    path: &Path,
    bytes: &[u8],
    entry: &config::Entry,
) -> Result<Document, ObservationError> {
    let text = std::str::from_utf8(bytes)
        .map_err(ObservationError::DocumentUtf8)?
        .to_owned();
    let previous = VERSION
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1))
        .map_err(|_| ObservationError::VersionExhausted)?;
    let uri = url::Url::from_file_path(root.join(path))
        .map_err(|_| ObservationError::FileUriUnavailable)?;
    Ok(Document {
        path: path.into(),
        uri,
        text,
        language: entry.language_id(path).into(),
        version: Version(previous + 1),
    })
}

fn verify(root: &Path, path: &Path, expected: &[u8]) -> Result<(), ObservationError> {
    let requested = path.to_str().ok_or(ObservationError::PathNotUtf8)?;
    paths::resolve_existing_typed(root, requested, true)
        .map_err(ObservationError::PathResolution)?;
    let workspace = WorkspaceRead::open(root).map_err(ObservationError::DocumentOpen)?;
    let bytes = workspace
        .read(path, FILE_EFFECT_MAX_BYTES)
        .map_err(ObservationError::DocumentRead)?;
    if bytes != expected {
        return Err(ObservationError::PublishedBytesChanged);
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub(in crate::tools) enum ObservationError {
    #[error("edit result is not an object")]
    ResultNotObject,
    #[error("LSP document version exhausted; restart the service")]
    VersionExhausted,
    #[error("LSP file URI cannot be encoded")]
    FileUriUnavailable,
    #[error("LSP path is not UTF-8")]
    PathNotUtf8,
    #[error("published file changed before diagnostics; observation unavailable")]
    PublishedBytesChanged,
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("LSP document is not UTF-8")]
    DocumentUtf8(#[source] std::str::Utf8Error),
    #[error("LSP document is not a readable regular file")]
    DocumentOpen(#[source] std::io::Error),
    #[error("LSP document reader stopped")]
    ReadTask(#[source] tokio::task::JoinError),
    #[error("LSP document read failed")]
    DocumentRead(#[source] grapt_tools::local::BoundedReadError),
    #[error("{0}")]
    PathResolution(#[source] paths::ResolveError),
}
