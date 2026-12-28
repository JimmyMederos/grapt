//! Session-owned MCP configuration. No capability or process environment is persisted.
//! Refresh snapshots.
// Copyright 2025 OpenAI. Modified by Grapt; see licenses/openai-codex/.
use grapt_extensions::mcp::{session_key, McpRegistry};
use grapt_extensions::{CatalogDocument, CatalogEnvironment, CatalogError, CatalogSources};
use grapt_session::config_binding::{self, ConfigBinding, ConfigBindingError, Selection};
use grapt_session::instruction::InstructionService;
use grapt_types::SessionId;
use serde_json::Value;
use std::path::Path;

#[cfg(test)]
pub(crate) mod tests;

/// Why a Session's bound MCP configuration could not be validated, read, or published.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionConfigError {
    #[error("Session identity is unreadable")]
    IdentityUnreadable,
    #[error("Session config requires a StateEngine identity")]
    MissingIdentity,
    #[error("Session identity is corrupt")]
    CorruptIdentity,
    #[error("Session config requires project scope")]
    RequiresProjectScope,
    #[error("Session config identity is invalid")]
    InvalidIdentityField,
    #[error("Session project is invalid")]
    InvalidProject,
    #[error("Session agent is invalid")]
    InvalidAgent,
    #[error("{0}")]
    BindingRead(#[from] ConfigBindingError),
    #[error("Session config binding differs from its current identity; provision again")]
    BindingIdentityMismatch,
    #[error("Session config changed during publication; retry the turn")]
    ChangedDuringPublication,
    #[error("{0}")]
    Gateway(#[from] grapt_store::gateway::GatewayError),
    #[error("Session config path must be a bounded absolute path")]
    InvalidPath,
    #[error("{0}")]
    Catalog(#[from] CatalogError),
    #[error("Session config must be outside repositories and .grapt ancestry")]
    NotUserOwned,
    #[error("Session config cannot be resolved")]
    CannotResolve,
    #[error("Session config origin exceeds its ancestor bound")]
    AncestorBoundExceeded,
    #[error("Session config is unreadable or lacks owner-only file protection")]
    UnreadableOrPermissions,
    #[error("Session config changed origin while reading")]
    OriginChanged,
    #[cfg(unix)]
    #[error("Session config metadata is unreadable")]
    MetadataUnreadable,
    #[cfg(unix)]
    #[error("Service owner is unreadable")]
    ServiceOwnerUnreadable,
    #[cfg(unix)]
    #[error("Session config is not owned by the service user")]
    OwnerMismatch,
    #[error("Session config JSON is invalid")]
    InvalidJson,
    #[error("Session config MCP environment differs from its project, agent or Session")]
    EnvironmentMismatch,
    #[error("Session config has no parent")]
    MissingParent,
    #[error("Session config was rebound during publication")]
    ReboundDuringPublication,
    #[error("Session placement is unreadable")]
    PlacementUnreadable,
    #[error("Session config was rebound; retry with its current MCP catalog")]
    Rebound,
}

impl From<SessionConfigError> for String {
    fn from(error: SessionConfigError) -> Self {
        error.to_string()
    }
}

pub(super) fn identity<S: grapt_session::inbox::ExposedStore>(
    inbox: &grapt_session::inbox::Inbox<S>,
    session: &SessionId,
) -> Result<
    (
        grapt_types::remote_mail::SourceProjectId,
        grapt_types::remote_mail::SourcePrincipalId,
    ),
    SessionConfigError,
> {
    let entry = InstructionService::entries(inbox.store(), session)
        .map_err(|_| SessionConfigError::IdentityUnreadable)?
        .into_iter()
        .find(|entry| entry.key.as_str() == "stateengine-identity")
        .ok_or(SessionConfigError::MissingIdentity)?;
    let value: Value =
        serde_json::from_str(&entry.value).map_err(|_| SessionConfigError::CorruptIdentity)?;
    if value["scope"] != "project" {
        return Err(SessionConfigError::RequiresProjectScope);
    }
    let field = |key| {
        value
            .get(key)
            .and_then(Value::as_str)
            .filter(|raw| !raw.is_empty() && raw.len() <= 256 && !raw.chars().any(char::is_control))
            .map(str::to_owned)
            .ok_or(SessionConfigError::InvalidIdentityField)
    };
    Ok((
        grapt_types::remote_mail::SourceProjectId::try_new(field("project_id")?)
            .map_err(|_| SessionConfigError::InvalidProject)?,
        grapt_types::remote_mail::SourcePrincipalId::try_new(field("agent_id")?)
            .map_err(|_| SessionConfigError::InvalidAgent)?,
    ))
}

fn current<S: grapt_session::inbox::ExposedStore>(
    inbox: &grapt_session::inbox::Inbox<S>,
    session: &SessionId,
) -> Result<Option<Selection>, SessionConfigError> {
    let binding = config_binding::read(inbox.store().connection(), session)?;
    if let Some(selection) = &binding {
        let binding = &selection.binding;
        if identity(inbox, session)? != (binding.project.clone(), binding.agent.clone()) {
            return Err(SessionConfigError::BindingIdentityMismatch);
        }
    }
    Ok(binding)
}

/// A seat without a configuration binding still has private connections.
/// Its identity alone excludes the automatic owner transport, regardless
/// of the instruction's contents or whether continuity is required.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Revision {
    Folder,
    Identity,
    Bound(u64),
}

impl Revision {
    pub(crate) fn resolver(self, registry: &McpRegistry) -> Option<crate::connections::Resolver> {
        match self {
            Self::Folder => registry.stateengine_resolver,
            Self::Identity | Self::Bound(_) => None,
        }
    }

    pub(crate) fn runtime_key(self, session: &SessionId, directory: &str) -> String {
        let sequence = match self {
            Self::Bound(sequence) => Some(sequence),
            Self::Folder | Self::Identity => None,
        };
        session_key(session, sequence, directory)
    }

    pub(crate) fn location(
        self,
        mcp: &McpRegistry,
        session: &SessionId,
        directory: &str,
    ) -> String {
        match self {
            Self::Folder => mcp.session_location(session, None, directory),
            Self::Identity | Self::Bound(_) => self.runtime_key(session, directory),
        }
    }
}

pub(crate) fn revision<S: grapt_session::inbox::ExposedStore>(
    inbox: &grapt_session::inbox::Inbox<S>,
    session: &SessionId,
) -> Result<Revision, SessionConfigError> {
    if let Some(binding) = current(inbox, session)? {
        return Ok(Revision::Bound(binding.sequence));
    }
    let instructions = InstructionService::entries(inbox.store(), session)
        .map_err(|_| SessionConfigError::IdentityUnreadable)?;
    Ok(
        if instructions
            .iter()
            .any(|entry| entry.key.as_str() == "stateengine-identity")
        {
            Revision::Identity
        } else {
            Revision::Folder
        },
    )
}

pub(crate) fn revision_via_writer(
    gateway: &grapt_session::inbox::InboxGateway,
    session: &SessionId,
) -> Result<Revision, SessionConfigError> {
    let owner = session.clone();
    gateway.exclusive_blocking(move |inbox| revision(inbox, &owner))?
}

/// Compare and publish in one writer turn, which a rebind's commit also
/// takes, so no rebind lands between the comparison and the publication.
pub(crate) async fn publish_current(
    gateway: &grapt_session::inbox::InboxGateway,
    session: &SessionId,
    expected: Revision,
    publish: impl FnOnce() + Send + 'static,
) -> Result<(), SessionConfigError> {
    let owner = session.clone();
    gateway
        .exclusive(move |inbox| {
            if revision(inbox, &owner)? != expected {
                return Err(SessionConfigError::ChangedDuringPublication);
            }
            publish();
            Ok(())
        })
        .await?
}

/// The actual opened bytes, not a path check followed by a second catalog read.
pub(crate) fn document(
    binding: &ConfigBinding,
    session: &SessionId,
    directory: &Path,
    service: &Path,
) -> Result<CatalogDocument, SessionConfigError> {
    let path = Path::new(&binding.path);
    if !path.is_absolute()
        || binding.path.len() > 4096
        || binding.path.chars().any(char::is_control)
    {
        return Err(SessionConfigError::InvalidPath);
    }
    let origin = grapt_plugin::PluginOrigin::LaunchExplicit;
    let check_origin = || {
        let origin = grapt_extensions::source_origin(path, origin, directory, service)?;
        if !grapt_extensions::user_owned(origin) {
            return Err(SessionConfigError::NotUserOwned);
        }
        let canonical =
            std::fs::canonicalize(path).map_err(|_| SessionConfigError::CannotResolve)?;
        if canonical
            .ancestors()
            .take(grapt_extensions::MAX_ANCESTORS + 1)
            .count()
            > grapt_extensions::MAX_ANCESTORS
        {
            return Err(SessionConfigError::AncestorBoundExceeded);
        }
        Ok(canonical)
    };
    let before = check_origin()?;
    let bytes =
        grapt_login::profile_security::read_owner_only_file(path, grapt_extensions::DOCUMENT_BYTES)
            .map_err(|_| SessionConfigError::UnreadableOrPermissions)?;
    if check_origin()? != before {
        return Err(SessionConfigError::OriginChanged);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if std::fs::metadata(path)
            .map_err(|_| SessionConfigError::MetadataUnreadable)?
            .uid()
            != std::fs::metadata(service)
                .map_err(|_| SessionConfigError::ServiceOwnerUnreadable)?
                .uid()
        {
            return Err(SessionConfigError::OwnerMismatch);
        }
    }
    let value = grapt_config::decode(&bytes, grapt_extensions::bounds()?)
        .map_err(|_| SessionConfigError::InvalidJson)?
        .into_value();
    let json = grapt_extensions::config_json(&value)?;
    let environment = &json["mcp"]["stateengine"]["environment"];
    if environment["STATEENGINE_PROJECT_ID"].as_str() != Some(binding.project.as_str())
        || environment["STATEENGINE_AGENT_ID"].as_str() != Some(binding.agent.as_str())
        || environment["SECODE_SESSION_ID"].as_str() != Some(session.as_str())
    {
        return Err(SessionConfigError::EnvironmentMismatch);
    }
    Ok(CatalogDocument {
        directory: path
            .parent()
            .ok_or(SessionConfigError::MissingParent)?
            .to_path_buf(),
        source: binding.path.clone(),
        origin,
        value,
    })
}

/// The sources with the binding read on the writer, so a test sees exactly
/// what the writer committed.
#[cfg(test)]
pub(super) fn sources(
    gateway: &grapt_session::inbox::InboxGateway,
    session: &SessionId,
    service: &Path,
    directory: &Path,
) -> Result<CatalogSources, SessionConfigError> {
    sources_with(
        || current_via_writer(gateway, session),
        session,
        service,
        directory,
    )
}

pub(crate) fn sources_via_gateway(
    gateway: &grapt_session::inbox::InboxGateway,
    session: &SessionId,
    service: &Path,
    directory: &Path,
) -> Result<CatalogSources, SessionConfigError> {
    sources_with(
        || {
            let session = session.clone();
            gateway
                .snapshot_source()
                .and_then(|source| source.project(move |inbox| current(inbox, &session)))?
        },
        session,
        service,
        directory,
    )
}

pub(crate) fn current_via_writer(
    gateway: &grapt_session::inbox::InboxGateway,
    session: &SessionId,
) -> Result<Option<Selection>, SessionConfigError> {
    let session = session.clone();
    gateway.exclusive_blocking(move |inbox| current(inbox, &session))?
}

pub(crate) fn sources_with(
    mut current_binding: impl FnMut() -> Result<Option<Selection>, SessionConfigError>,
    session: &SessionId,
    service: &Path,
    directory: &Path,
) -> Result<CatalogSources, SessionConfigError> {
    let binding = current_binding()?;
    let mut environment = CatalogEnvironment::read(service)?;
    let Some(binding) = binding else {
        return Ok(CatalogSources::read(directory, environment)?);
    };
    environment.clear_explicit();
    let mut sources = CatalogSources::read(directory, environment)?;
    let document = document(&binding.binding, session, directory, service)?;
    if current_binding()?.as_ref() != Some(&binding) {
        return Err(SessionConfigError::ReboundDuringPublication);
    }
    sources
        .document_paths
        .push(Path::new(&binding.binding.path).to_path_buf());
    sources.documents.push(document);
    Ok(sources)
}

/// The key `session`'s MCP connections are held under, at the config
/// revision the writer records now.
pub(crate) fn registry_key(
    mcp: &McpRegistry,
    gateway: &grapt_session::inbox::InboxGateway,
    session: &SessionId,
    directory: &str,
) -> Result<String, SessionConfigError> {
    let revision = super::read_projection::blocking(|| revision_via_writer(gateway, session))?;
    Ok(revision.location(mcp, session, directory))
}

/// Refuse a previously planned route before it receives replacement custody.
pub(crate) fn validate_registry_key<S: grapt_session::inbox::ExposedStore>(
    inbox: &grapt_session::inbox::Inbox<S>,
    session: &SessionId,
    key: &str,
) -> Result<(), SessionConfigError> {
    validate_registry_key_on(inbox, session, key)
}

pub(crate) fn validate_registry_key_on<S: grapt_session::inbox::ExposedStore>(
    inbox: &grapt_session::inbox::Inbox<S>,
    session: &SessionId,
    key: &str,
) -> Result<(), SessionConfigError> {
    let revision = revision(inbox, session)?;
    if revision == Revision::Folder {
        return Ok(());
    }
    let record = grapt_session::SessionStore::new(inbox.store().connection())
        .record(session)
        .map_err(|_| SessionConfigError::PlacementUnreadable)?;
    if key != revision.runtime_key(session, record.placement.directory()) {
        return Err(SessionConfigError::Rebound);
    }
    Ok(())
}
