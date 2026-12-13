//! Session-owned MCP configuration. No capability or process environment is persisted.
//! Refresh snapshots.
// Copyright 2025 OpenAI. Modified by Grapt; see licenses/openai-codex/.
use crate::catalog_config::{self, CatalogDocument, CatalogEnvironment, CatalogSources};
use grapt_session::config_binding::{self, ConfigBinding, Selection};
use grapt_session::instruction::InstructionService;
use grapt_types::SessionId;
use serde_json::Value;
use std::path::Path;

#[cfg(test)]
pub(crate) mod tests;

pub(super) fn identity<S: grapt_session::inbox::ExposedStore>(
    inbox: &grapt_session::inbox::Inbox<S>,
    session: &SessionId,
) -> Result<
    (
        grapt_types::remote_mail::SourceProjectId,
        grapt_types::remote_mail::SourcePrincipalId,
    ),
    String,
> {
    let entry = InstructionService::entries(inbox.store(), session)
        .map_err(|_| "Session identity is unreadable")?
        .into_iter()
        .find(|entry| entry.key.as_str() == "stateengine-identity")
        .ok_or("Session config requires a StateEngine identity")?;
    let value: Value =
        serde_json::from_str(&entry.value).map_err(|_| "Session identity is corrupt")?;
    if value["scope"] != "project" {
        return Err("Session config requires project scope".into());
    }
    let field = |key| {
        value
            .get(key)
            .and_then(Value::as_str)
            .filter(|raw| !raw.is_empty() && raw.len() <= 256 && !raw.chars().any(char::is_control))
            .map(str::to_owned)
            .ok_or_else(|| "Session config identity is invalid".to_owned())
    };
    Ok((
        grapt_types::remote_mail::SourceProjectId::try_new(field("project_id")?)
            .map_err(|_| "Session project is invalid")?,
        grapt_types::remote_mail::SourcePrincipalId::try_new(field("agent_id")?)
            .map_err(|_| "Session agent is invalid")?,
    ))
}

fn current<S: grapt_session::inbox::ExposedStore>(
    inbox: &grapt_session::inbox::Inbox<S>,
    session: &SessionId,
) -> Result<Option<Selection>, String> {
    let binding = config_binding::read(inbox.store().connection(), session)
        .map_err(|error| error.to_string())?;
    if let Some(selection) = &binding {
        let binding = &selection.binding;
        if identity(inbox, session)? != (binding.project.clone(), binding.agent.clone()) {
            return Err(
                "Session config binding differs from its current identity; provision again".into(),
            );
        }
    }
    Ok(binding)
}

pub(crate) fn revision<S: grapt_session::inbox::ExposedStore>(
    inbox: &grapt_session::inbox::Inbox<S>,
    session: &SessionId,
) -> Result<Option<u64>, String> {
    current(inbox, session).map(|selection| selection.map(|selection| selection.sequence))
}

/// Compare and publish in one writer turn, which a rebind's commit also
/// takes, so no rebind lands between the comparison and the publication.
pub(crate) async fn publish_current(
    gateway: &grapt_session::inbox::InboxGateway,
    session: &SessionId,
    expected: Option<u64>,
    publish: impl FnOnce() + Send + 'static,
) -> Result<(), String> {
    let owner = session.clone();
    gateway
        .exclusive(move |inbox| {
            if revision(inbox, &owner)? != expected {
                return Err("Session config changed during publication; retry the turn".into());
            }
            publish();
            Ok(())
        })
        .await
        .map_err(|error| error.to_string())?
}

/// The actual opened bytes, not a path check followed by a second catalog read.
pub(crate) fn document(
    binding: &ConfigBinding,
    session: &SessionId,
    directory: &Path,
    service: &Path,
) -> Result<CatalogDocument, String> {
    let path = Path::new(&binding.path);
    if !path.is_absolute()
        || binding.path.len() > 4096
        || binding.path.chars().any(char::is_control)
    {
        return Err("Session config path must be a bounded absolute path".into());
    }
    let origin = grapt_plugin::PluginOrigin::LaunchExplicit;
    let check_origin = || {
        let origin = crate::catalog_origin::source_origin(path, origin, directory, service)
            .map_err(|error| error.to_string())?;
        if !catalog_config::user_owned(origin) {
            return Err(
                "Session config must be outside repositories and .grapt ancestry".to_owned(),
            );
        }
        let canonical =
            std::fs::canonicalize(path).map_err(|_| "Session config cannot be resolved")?;
        if canonical
            .ancestors()
            .take(catalog_config::MAX_ANCESTORS + 1)
            .count()
            > catalog_config::MAX_ANCESTORS
        {
            return Err("Session config origin exceeds its ancestor bound".to_owned());
        }
        Ok(canonical)
    };
    let before = check_origin()?;
    let bytes =
        grapt_login::profile_security::read_owner_only_file(path, catalog_config::DOCUMENT_BYTES)
            .map_err(|_| "Session config is unreadable or lacks owner-only file protection")?;
    if check_origin()? != before {
        return Err("Session config changed origin while reading".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if std::fs::metadata(path)
            .map_err(|_| "Session config metadata is unreadable")?
            .uid()
            != std::fs::metadata(service)
                .map_err(|_| "Service owner is unreadable")?
                .uid()
        {
            return Err("Session config is not owned by the service user".into());
        }
    }
    let value = grapt_config::decode(
        &bytes,
        catalog_config::bounds().map_err(|error| error.to_string())?,
    )
    .map_err(|_| "Session config JSON is invalid")?
    .into_value();
    let json = crate::catalog_config::config_json(&value).map_err(|error| error.to_string())?;
    let environment = &json["mcp"]["stateengine"]["environment"];
    if environment["STATEENGINE_PROJECT_ID"].as_str() != Some(binding.project.as_str())
        || environment["STATEENGINE_AGENT_ID"].as_str() != Some(binding.agent.as_str())
        || environment["SECODE_SESSION_ID"].as_str() != Some(session.as_str())
    {
        return Err(
            "Session config MCP environment differs from its project, agent or Session".into(),
        );
    }
    Ok(CatalogDocument {
        directory: path
            .parent()
            .ok_or("Session config has no parent")?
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
) -> Result<CatalogSources, String> {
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
) -> Result<CatalogSources, String> {
    sources_with(
        || {
            let session = session.clone();
            gateway
                .snapshot_source()
                .and_then(|source| source.project(move |inbox| current(inbox, &session)))
                .map_err(|error| error.to_string())?
        },
        session,
        service,
        directory,
    )
}

pub(crate) fn current_via_writer(
    gateway: &grapt_session::inbox::InboxGateway,
    session: &SessionId,
) -> Result<Option<Selection>, String> {
    let session = session.clone();
    gateway
        .exclusive_blocking(move |inbox| current(inbox, &session))
        .map_err(|error| error.to_string())?
}

pub(crate) fn sources_with(
    mut current_binding: impl FnMut() -> Result<Option<Selection>, String>,
    session: &SessionId,
    service: &Path,
    directory: &Path,
) -> Result<CatalogSources, String> {
    let binding = current_binding()?;
    let mut environment = CatalogEnvironment::read(service).map_err(|error| error.to_string())?;
    let Some(binding) = binding else {
        return CatalogSources::read(directory, environment).map_err(|error| error.to_string());
    };
    environment.clear_explicit();
    let mut sources =
        CatalogSources::read(directory, environment).map_err(|error| error.to_string())?;
    let document = document(&binding.binding, session, directory, service)?;
    if current_binding()?.as_ref() != Some(&binding) {
        return Err("Session config was rebound during publication".into());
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
    gateway: &grapt_session::inbox::InboxGateway,
    session: &SessionId,
    directory: &str,
) -> Result<String, String> {
    let owner = session.clone();
    let revision = super::read_projection::blocking(|| {
        gateway.exclusive_blocking(move |inbox| revision(inbox, &owner))
    })
    .map_err(|error| error.to_string())??;
    Ok(key_for_revision(session, directory, revision))
}

pub(crate) fn key_for_revision(
    session: &SessionId,
    directory: &str,
    revision: Option<u64>,
) -> String {
    let directory = grapt_types::path::comparison_key(directory);
    match revision {
        Some(sequence) => format!("session:{session}:{sequence}:{directory}"),
        None => directory,
    }
}

/// Refuse a previously planned route before it receives replacement custody.
pub(crate) fn validate_registry_key<S: grapt_session::inbox::ExposedStore>(
    inbox: &grapt_session::inbox::Inbox<S>,
    session: &SessionId,
    key: &str,
) -> Result<(), String> {
    validate_registry_key_on(inbox, session, key)
}

pub(crate) fn validate_registry_key_on<S: grapt_session::inbox::ExposedStore>(
    inbox: &grapt_session::inbox::Inbox<S>,
    session: &SessionId,
    key: &str,
) -> Result<(), String> {
    let Some(selection) = current(inbox, session)? else {
        return Ok(());
    };
    let record = grapt_session::SessionStore::new(inbox.store().connection())
        .record(session)
        .map_err(|_| "Session placement is unreadable")?;
    if key
        != key_for_revision(
            session,
            record.placement.directory(),
            Some(selection.sequence),
        )
    {
        return Err("Session config was rebound; retry with its current MCP catalog".into());
    }
    Ok(())
}
