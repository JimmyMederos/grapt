//! The seat a user names in their own configuration. Only the user's own
//! documents are read, and one that turns out to belong to a repository is
//! refused: the seat speaks with the owner's authority.
use crate::catalog_config::{refusal_text, user_documents, user_owned, CatalogDocument};
use grapt_config::ConfigValue;
use grapt_stateengine_ipc::{AgentId, AgentSelector, ProjectId};
use std::path::{Path, PathBuf};

const KEY: &str = "stateengine_seat";

/// Where the host runs and which external seat this service reports for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SeatConfig {
    /// The StateEngine state home holding `endpoint.json`.
    pub(super) home: PathBuf,
    /// The StateEngine binary the endpoint pins.
    pub(super) binary: PathBuf,
    pub(super) project: ProjectId,
    pub(super) agent: AgentSelector,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum SeatConfigError {
    #[error("{0}")]
    Catalog(crate::catalog_config::CatalogError),
    #[error("{}", refusal_text(&source.to_string(), .path))]
    Declaration {
        path: PathBuf,
        #[source]
        source: DeclarationError,
    },
}

#[derive(Debug, thiserror::Error)]
pub(super) enum DeclarationError {
    #[error("project config cannot configure a StateEngine seat")]
    Project,
    #[error("stateengine_seat must be an object")]
    Object,
    #[error("stateengine_seat does not take {0:?}")]
    UnknownKey(String),
    #[error("stateengine_seat.{0} must be a nonempty string")]
    MissingText(&'static str),
    #[error("stateengine_seat.{0} must be an absolute path")]
    RelativePath(&'static str),
}

/// The seat the service's user configuration names. Without a configured
/// catalog home there is no user configuration, so there is no seat.
pub(super) fn read(service_root: &Path) -> Result<Option<SeatConfig>, SeatConfigError> {
    match user_documents(service_root).map_err(SeatConfigError::Catalog)? {
        Some(documents) => from_documents(&documents),
        None => Ok(None),
    }
}

/// The last declaration wins; one in a repository's document refuses.
pub(super) fn from_documents(
    documents: &[CatalogDocument],
) -> Result<Option<SeatConfig>, SeatConfigError> {
    let mut selected = None;
    for document in documents {
        let Some(value) = document.value.get(KEY) else {
            continue;
        };
        let parsed = if user_owned(document.origin) {
            parse(value.value())
        } else {
            Err(DeclarationError::Project)
        };
        selected = Some(parsed.map_err(|source| SeatConfigError::Declaration {
            path: PathBuf::from(&document.source),
            source,
        })?);
    }
    Ok(selected)
}

fn parse(value: &ConfigValue) -> Result<SeatConfig, DeclarationError> {
    let entries = value.as_object().ok_or(DeclarationError::Object)?;
    if let Some((unknown, _)) = entries
        .iter()
        .find(|(key, _)| !["home", "binary", "project", "agent"].contains(&key.value().as_str()))
    {
        return Err(DeclarationError::UnknownKey(
            unknown.value().as_str().to_owned(),
        ));
    }
    let text = |name: &'static str| {
        value
            .get(name)
            .and_then(|value| value.value().as_str())
            .filter(|text| !text.is_empty())
            .ok_or(DeclarationError::MissingText(name))
    };
    let path = |name: &'static str| {
        let path = PathBuf::from(text(name)?);
        if path.is_absolute() {
            Ok(path)
        } else {
            Err(DeclarationError::RelativePath(name))
        }
    };
    Ok(SeatConfig {
        home: path("home")?,
        binary: path("binary")?,
        project: ProjectId(text("project")?.to_owned()),
        agent: match text("agent")? {
            id if id.starts_with("ag_") => AgentSelector::Id(AgentId(id.to_owned())),
            name => AgentSelector::Name(name.to_owned()),
        },
    })
}
