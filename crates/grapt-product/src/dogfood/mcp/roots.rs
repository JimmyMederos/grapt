//! Workspace roots belong to the approved connection, outside model catalogs.
//! Client request dispatch extends the existing handlers.
// Copyright 2025 OpenAI. Modified by Grapt; see licenses/openai-codex/.
use super::{Declaration, McpRegistry};
mod authority;
use crate::dogfood::catalog_config::{user_owned, CatalogDocument, CatalogSources};
pub(super) use authority::Authority;
pub(crate) use authority::{EditGuard, Revision};
use grapt_mcp::host::RootsError;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Config {
    // Keep the placement spelling for approval ownership; the advertised root
    // resolves parent segments before URL normalization can change their meaning.
    location: PathBuf,
    workspace: PathBuf,
    additional: Vec<PathBuf>,
}

impl Config {
    pub(in crate::dogfood) fn read(
        sources: &CatalogSources,
        workspace: &str,
    ) -> Result<Self, RootConfigurationError> {
        let mut additional = Vec::new();
        for document in &sources.documents {
            let Some(roots) = document.value.get("mcpRoots") else {
                continue;
            };
            let roots = roots
                .value()
                .as_array()
                .filter(|roots| roots.len() <= 32)
                .ok_or_else(|| {
                    RootConfigurationError::document(document, RootPathError::ArrayBounds)
                })?;
            let paths = roots
                .iter()
                .map(|root| {
                    root.value()
                        .as_str()
                        .ok_or(RootPathError::NonPathEntry)
                        .and_then(path)
                })
                .collect::<Result<Vec<_>, _>>()
                .map_err(|reason| RootConfigurationError::document(document, reason))?;
            // A repository can configure a server, but cannot disclose other
            // folders through a declaration that a model or checkout controls.
            if user_owned(document.origin) {
                additional = paths;
            }
        }
        additional.sort();
        additional.dedup();
        Ok(Self {
            location: PathBuf::from(workspace),
            workspace: workspace_path(workspace)?,
            additional,
        })
    }

    fn response(&self) -> Result<Value, RootsError> {
        let mut seen = BTreeSet::new();
        let mut roots = Vec::new();
        for path in std::iter::once(&self.workspace).chain(&self.additional) {
            // These are validated declarations, not filesystem access grants.
            // Never block the protocol reader probing a disk or network share.
            let uri = url::Url::from_file_path(path)
                .map_err(|_| RootsError::InvalidUri)?
                .to_string();
            if uri.len() > 16_384 {
                return Err(RootsError::UriBound);
            }
            if seen.insert(uri.clone()) {
                roots.push(json!({"uri":uri}));
            }
        }
        Ok(json!({"roots":roots}))
    }
}

fn absolute_path(value: &str) -> Result<&Path, RootPathError> {
    let path = Path::new(value);
    if value.len() > 4096 || value.chars().any(char::is_control) || !path.is_absolute() {
        return Err(RootPathError::NotBoundedAbsolute);
    }
    Ok(path)
}

fn path(value: &str) -> Result<PathBuf, RootPathError> {
    let path = absolute_path(value)?;
    if path
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(RootPathError::ParentTraversal);
    }
    Ok(path.components().collect())
}

fn workspace_path(value: &str) -> Result<PathBuf, RootConfigurationError> {
    let path = absolute_path(value)?;
    if path
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
        // Catalog preparation already reads this directory. Resolve only this
        // placement spelling here, never on the protocol reader or for a user root.
        return std::fs::canonicalize(path).map_err(RootConfigurationError::WorkspaceUnreadable);
    }
    Ok(path.components().collect())
}

#[derive(Debug, Default)]
struct Snapshot {
    config: Option<Config>,
    asked: bool,
    changed: bool,
    retired: bool,
}

#[derive(Debug, Default)]
pub(crate) struct State(Mutex<Snapshot>);

impl State {
    pub(crate) fn new(config: Option<Config>) -> Arc<Self> {
        Arc::new(Self(Mutex::new(Snapshot {
            config,
            ..Snapshot::default()
        })))
    }

    pub(crate) fn set(&self, config: Option<Config>) -> Result<(), RootAuthorityError> {
        let mut state = self
            .0
            .lock()
            .map_err(|_| RootAuthorityError::CustodyUnavailable)?;
        let config = config.filter(|_| !state.retired);
        if state.config != config {
            state.config = config;
            state.changed |= state.asked;
        }
        Ok(())
    }

    pub(crate) fn revoke(&self) {
        // A poisoned state cannot answer a request, so it already fails closed.
        let _ = self.set(None);
    }

    pub(crate) fn retire(&self) {
        if let Ok(mut state) = self.0.lock() {
            state.retired = true;
            state.config = None;
            state.changed |= state.asked;
        }
    }

    pub(crate) fn response(&self) -> Result<Value, RootsError> {
        let config = {
            let mut state = self.0.lock().map_err(|_| RootsError::CustodyUnavailable)?;
            state.asked = true;
            state.changed = false;
            state.config.clone()
        };
        config.map_or_else(|| Ok(json!({"roots":[]})), |config| config.response())
    }

    pub(crate) fn take_changed(&self) -> Result<bool, RootsError> {
        let mut state = self.0.lock().map_err(|_| RootsError::CustodyUnavailable)?;
        Ok(std::mem::take(&mut state.changed))
    }
}

impl McpRegistry {
    pub(crate) fn roots_revision(&self) -> Result<Revision, RootAuthorityError> {
        self.roots_authority
            .lock()
            .map_err(|_| RootAuthorityError::CustodyUnavailable)?
            .revision()
    }

    pub(crate) fn edit_roots(
        &self,
        workspace: Option<&str>,
        server: &str,
    ) -> Result<EditGuard, RootAuthorityError> {
        Authority::edit(&self.roots_authority, workspace, server)
    }

    pub(crate) async fn configure_roots(
        &self,
        location: &str,
        roots: &Config,
        declared: &BTreeMap<String, Declaration>,
        revision: Revision,
    ) -> Result<(), RootAuthorityError> {
        let runtime = self
            .runtime
            .lock()
            .await
            .get(location)
            .cloned()
            .unwrap_or_default();
        let mut locations = self.entries.lock().await;
        let mut authority = self
            .roots_authority
            .lock()
            .map_err(|_| RootAuthorityError::CustodyUnavailable)?;
        authority.validate(revision)?;
        if !super::release_over_bound(
            &mut locations,
            location,
            self.retained_locations,
            self.clock.now().as_millis(),
        ) {
            return Err(RootAuthorityError::LocationCapacity);
        }
        let held = locations.entry(location.into()).or_default();
        authority.configure(location, roots, declared, &runtime)?;
        let mut permitted = declared.clone();
        permitted.extend(runtime);
        held.roots = Some(Prepared {
            config: roots.clone(),
            revision,
            permitted,
        });
        Ok(())
    }

    pub(crate) async fn roots_for(
        &self,
        location: &str,
        server: &str,
        declaration: &Declaration,
    ) -> Arc<State> {
        let locations = self.entries.lock().await;
        let prepared = locations.get(location).and_then(|held| held.roots.as_ref());
        let Ok(mut authority) = self.roots_authority.lock() else {
            return State::new(None);
        };
        authority.connect(location, server, declaration, prepared)
    }
}

#[derive(Debug)]
pub(crate) struct Prepared {
    config: Config,
    revision: Revision,
    permitted: BTreeMap<String, Declaration>,
}

impl grapt_mcp::host::WorkspaceRoots for State {
    fn response(&self) -> Result<Value, RootsError> {
        State::response(self)
    }
    fn take_changed(&self) -> Result<bool, RootsError> {
        State::take_changed(self)
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RootConfigurationError {
    #[error("{detail}")]
    Document {
        detail: String,
        #[source]
        source: RootPathError,
    },
    #[error("{0}")]
    Path(#[from] RootPathError),
    #[error("MCP workspace is unreadable")]
    WorkspaceUnreadable(#[source] std::io::Error),
}

impl RootConfigurationError {
    fn document(document: &CatalogDocument, source: RootPathError) -> Self {
        Self::Document {
            detail: document.refusal(&source.to_string()),
            source,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RootPathError {
    #[error("mcpRoots must be an array of at most 32 paths")]
    ArrayBounds,
    #[error("mcpRoots entries must be absolute directory paths")]
    NonPathEntry,
    #[error("MCP roots require bounded absolute directory paths")]
    NotBoundedAbsolute,
    #[error("mcpRoots entries must not contain parent traversal")]
    ParentTraversal,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RootAuthorityError {
    #[error("MCP roots custody unavailable")]
    CustodyUnavailable,
    #[error("MCP configuration is changing; retry roots discovery")]
    RevisionUnavailable,
    #[error("MCP configuration changed while reading roots; retry")]
    RevisionChanged,
    #[error("MCP configuration edit capacity reached")]
    EditingCapacity,
    #[error("MCP location capacity reached")]
    LocationCapacity,
}
