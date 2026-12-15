//! Read the last-known catalog first, then refresh without holding input.
//! Refresh fencing (Apache-2.0).
// Copyright 2025 OpenAI. Modified for Grapt's existing DTO controller.

use super::*;
use std::path::{Path, PathBuf};

mod disk;
mod draft {
    //! Persist explicit catalog choices in the profile-local cache.
    use super::*;

    impl<C: Connection> Client<C> {
        pub(in crate::client) fn persist_catalog_choice(&mut self) {
            let (Some(root), Some(project)) = (&self.catalog_refresh.root, self.catalogs.project())
            else {
                return;
            };
            let result = (|| -> Result<(), CatalogCacheError> {
                if let Some(mut snapshot) =
                    disk::load(root, project, self.bounds.max_response_bytes)?
                {
                    snapshot.choice = Choice::current(self);
                    disk::save(root, project, &snapshot, self.bounds.max_response_bytes)?;
                }
                Ok(())
            })();
            if let Err(error) = result {
                self.catalog_refresh.note = Some(error.to_string());
            }
        }
    }
}
mod repository;
#[cfg(test)]
mod tests;

#[derive(Debug, Default)]
pub(super) struct State {
    pub(super) binding: Option<Binding>,
    pub(super) hidden_agents: Vec<crate::wire::AgentWireId>,
    repository: Option<repository::Read>,
    repository_note: Option<String>,
    root: Option<PathBuf>,
    validated: bool,
    job: Option<Job>,
    note: Option<String>,
    wanted: Option<(
        Option<crate::wire::AgentWireId>,
        Option<crate::wire::ModelRow>,
    )>,
    /// The service published a new provider generation since the surface
    /// last asked; its models may differ from the ones shown.
    providers_changed: bool,
}

impl State {
    pub(super) fn reading_repository(&self) -> bool {
        self.repository.is_some()
    }

    pub(super) fn enabled(&self) -> bool {
        self.root.is_some()
    }
}

#[derive(Debug)]
pub(super) struct Binding {
    pub(super) session: SessionWireId,
    pub(super) project: crate::wire::ProjectRow,
    pub(super) directory: String,
}

#[derive(Debug)]
struct Job {
    project: crate::wire::ProjectRow,
    phase: usize,
    pending: bool,
    parts: Snapshot,
    session: Option<SessionWireId>,
}

#[derive(Debug, thiserror::Error)]
enum CatalogCacheError {
    #[error("catalog cache is not a regular file")]
    NotRegularFile,
    #[error("catalog cache metadata: {:?}", .0.kind())]
    Metadata(#[source] std::io::Error),
    #[error("catalog cache read: {:?}", .0.kind())]
    Open(#[source] std::io::Error),
    #[error("{0}")]
    Read(#[source] std::io::Error),
    #[error("catalog cache exceeds its byte bound")]
    FileTooLarge,
    #[error("catalog cache is invalid")]
    InvalidDocument(#[source] serde_json::Error),
    #[error("catalog cache response exceeds its byte bound")]
    ResponseTooLarge,
    #[error("cached agent catalog is invalid")]
    CachedAgents(#[source] crate::wire::WireError),
    #[error("cached model catalog is invalid")]
    CachedModels(#[source] crate::wire::WireError),
    #[error("cached default model is invalid")]
    CachedDefault(#[source] crate::wire::WireError),
    #[error("invalid agent catalog")]
    InvalidAgents(#[source] serde_json::Error),
    #[error("invalid model catalog")]
    InvalidModels(#[source] serde_json::Error),
    #[error("invalid default model")]
    InvalidDefault(#[source] serde_json::Error),
    #[error("catalog cache encoding failed")]
    Encode(#[source] serde_json::Error),
    #[error("catalog cache write count exhausted")]
    WriteCountExhausted,
    #[error("catalog cache create: {:?}", .0.kind())]
    Create(#[source] std::io::Error),
    #[error("catalog cache write: {:?}", .0.kind())]
    Write(#[source] std::io::Error),
}

#[derive(Debug, Default)]
struct Snapshot {
    agents: Vec<u8>,
    models: Vec<u8>,
    default: Vec<u8>,
    choice: Option<Choice>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Choice {
    agent: crate::wire::AgentWireId,
    model: crate::wire::ModelWireId,
    provider: crate::wire::ProviderWireId,
    variant: Option<crate::wire::ModelVariantWireId>,
}

impl Choice {
    fn current<C: Connection>(client: &Client<C>) -> Option<Self> {
        let agent = client.catalogs.agent()?;
        let model = client.catalogs.model()?;
        Some(Self {
            agent: agent.clone(),
            model: model.id.clone(),
            provider: model.provider_id.clone(),
            variant: model.variant.clone(),
        })
    }
}

impl Snapshot {
    fn validate(&self, bound: usize) -> Result<(), CatalogCacheError> {
        if [&self.agents, &self.models, &self.default]
            .iter()
            .any(|body| body.len() > bound)
        {
            return Err(CatalogCacheError::ResponseTooLarge);
        }
        crate::wire::decode_agents(&self.agents).map_err(CatalogCacheError::CachedAgents)?;
        crate::wire::decode_models(&self.models).map_err(CatalogCacheError::CachedModels)?;
        crate::wire::decode_model_default(&self.default)
            .map_err(CatalogCacheError::CachedDefault)?;
        Ok(())
    }
}

impl<C: Connection> Client<C> {
    /// Revalidate the existing location after a provider connection changes.
    pub fn refresh_connection_catalog(&mut self) -> Result<(), ClientError> {
        self.refused()?;
        let agent = self.catalogs.agent().cloned();
        let model = self.catalogs.model().cloned();
        if self.catalog_refresh.enabled() {
            self.start_catalog_refresh()?;
            self.remember_catalog_selection(agent, model);
            Ok(())
        } else {
            self.refresh_catalog()
        }
    }

    /// The profile owns this expendable cache; it contains catalog DTOs only,
    /// never account credentials or permission decisions.
    pub fn set_catalog_profile(&mut self, root: &Path) {
        self.catalog_refresh.root = Some(root.to_path_buf());
    }

    /// Whether the service published new providers since the last call; the
    /// surface then revalidates its catalog with [`Self::refresh_connection_catalog`].
    pub fn take_providers_changed(&mut self) -> bool {
        std::mem::take(&mut self.catalog_refresh.providers_changed)
    }

    /// A `providers.changed` advisory: live and without data. Empty data is
    /// also what makes it global: an envelope's session is read from
    /// `data.sessionID`, so no session-scoped frame passes this check.
    pub(super) fn providers_changed(&mut self, envelope: &EventEnvelope) -> bool {
        let advisory = envelope.created.is_some()
            && envelope.durable.is_none()
            && envelope
                .data
                .as_object()
                .is_some_and(serde_json::Map::is_empty);
        self.catalog_refresh.providers_changed |= advisory;
        advisory
    }

    pub fn catalog_status(&self) -> Option<&str> {
        self.catalog_refresh.note.as_deref()
    }

    /// Live choices have completed validation for the selected project.
    pub fn catalog_validated(&self) -> bool {
        !self.catalog_refresh.enabled() || self.catalog_refresh.validated
    }

    pub fn catalog_pending(&self) -> bool {
        self.catalog_refresh.job.is_some()
    }

    /// Whether a catalog-lane read, the catalog job's or the repository
    /// status's, is in flight.
    pub(super) fn catalog_in_flight(&self) -> bool {
        self.catalog_refresh
            .job
            .as_ref()
            .is_some_and(|job| job.pending)
            || self
                .catalog_refresh
                .repository
                .as_ref()
                .is_some_and(repository::Read::pending)
    }

    pub(crate) fn catalog_in_background(&self) -> bool {
        self.catalog_refresh.enabled()
    }

    pub(super) fn start_catalog_refresh(&mut self) -> Result<(), ClientError> {
        // A refused service gets no new catalog job; its refusal stands.
        self.refused()?;
        self.connection.cancel_catalog();
        self.catalog_refresh.validated = false;
        self.catalog_refresh.repository = None;
        self.catalog_refresh.repository_note = None;
        self.command_catalog.reset();
        self.catalog_refresh.wanted = None;
        self.catalog_refresh.hidden_agents.clear();
        self.catalogs.clear_rosters();
        let project = self
            .catalogs
            .project()
            .cloned()
            .ok_or(ClientError::NoProject)?;
        let root = self
            .catalog_refresh
            .root
            .as_ref()
            .ok_or(ClientError::NoProject)?;
        match disk::load(root, &project, self.bounds.max_response_bytes) {
            Ok(Some(snapshot)) => {
                self.install_catalog(&snapshot)?;
                self.catalog_refresh.note = Some("Catalog: cached; refreshing…".into());
            }
            Ok(None) => {
                self.catalog_refresh.note = Some("Catalog: loading… Drafts stay editable.".into())
            }
            Err(error) => self.catalog_refresh.note = Some(format!("Catalog: refreshing; {error}")),
        }
        self.catalog_refresh.job = Some(Job {
            session: self
                .catalog_refresh
                .binding
                .as_ref()
                .filter(|bound| bound.project == project)
                .map(|bound| bound.session.clone()),
            project,
            phase: 0,
            pending: false,
            parts: Snapshot::default(),
        });
        Ok(())
    }

    pub(super) fn remember_catalog_selection(
        &mut self,
        agent: Option<crate::wire::AgentWireId>,
        model: Option<crate::wire::ModelRow>,
    ) {
        self.catalog_refresh.wanted = Some((agent, model));
    }

    fn install_catalog(&mut self, snapshot: &Snapshot) -> Result<(), ClientError> {
        let agents = crate::wire::decode_agents(&snapshot.agents)?;
        let models = crate::wire::decode_models(&snapshot.models)?;
        let default = crate::wire::decode_model_default(&snapshot.default)?;
        self.install_catalog_rows(agents, models, default);
        Ok(())
    }

    fn install_catalog_rows(
        &mut self,
        agents: Vec<crate::wire::AgentRow>,
        models: Vec<crate::wire::ModelRow>,
        default: Option<crate::wire::ModelRow>,
    ) {
        self.install_agents(agents);
        let bounded = self.keep_catalog(models, self.bounds.max_model_rows);
        self.catalogs.set_models(bounded);
        self.catalogs.set_default_model(default);
    }

    /// Install already decoded target catalogs without a request or cache read.
    /// Old source jobs must not publish over the newly attached checkout.
    pub(super) fn install_attachment_catalog(
        &mut self,
        agents: Vec<crate::wire::AgentRow>,
        models: Vec<crate::wire::ModelRow>,
        default: Option<crate::wire::ModelRow>,
    ) {
        self.connection.cancel_catalog();
        self.catalog_refresh.job = None;
        self.catalog_refresh.repository = None;
        self.catalog_refresh.repository_note = None;
        self.catalog_refresh.wanted = None;
        self.catalog_refresh.note = None;
        self.catalog_refresh.validated = true;
        self.command_catalog.reset();
        self.install_catalog_rows(agents, models, default);
    }

    /// A refused service answers no catalog read: a waiting catalog or
    /// repository read ends, saying why.
    pub(super) fn refuse_catalog(&mut self, refusal: &str) {
        if self.catalog_in_flight() {
            self.connection.cancel_catalog();
        }
        if self.catalog_refresh.job.take().is_some() {
            self.catalog_refresh.note = Some(format!("Catalog refresh failed: {refusal}"));
        }
        if self.catalog_refresh.repository.take().is_some() {
            self.catalog_refresh.repository_note = Some(refusal.to_owned());
        }
    }

    pub(super) fn advance_catalog(&mut self) -> bool {
        let Some(mut job) = self.catalog_refresh.job.take() else {
            return self.advance_repository();
        };
        if !self.catalogs.project_matches(&job.project) {
            self.connection.cancel_catalog();
            return false;
        }
        let operation = [
            Operation::Catalog(CatalogOperation::AgentList),
            Operation::Catalog(CatalogOperation::ModelList),
            Operation::Catalog(CatalogOperation::ModelDefault),
        ][job.phase];
        let result = (|| -> Result<Option<Vec<u8>>, ClientError> {
            let response = if job.pending {
                self.connection.poll_catalog()?
            } else {
                let mut request = WireRequest::new(operation, None, None)?
                    .with_query("location[directory]", &job.project.worktree);
                if let Some(session) = &job.session {
                    request = request.with_query("session", crate::wire::Spelled::spelled(session));
                }
                self.connection.begin_catalog(&request)?
            };
            response
                .map(|response| self.accept_response(operation, response))
                .transpose()
        })();
        match result {
            Ok(None) => {
                job.pending = true;
                self.catalog_refresh.job = Some(job);
                false
            }
            Ok(Some(bytes)) => {
                match job.phase {
                    0 => job.parts.agents = bytes,
                    1 => job.parts.models = bytes,
                    _ => job.parts.default = bytes,
                }
                job.phase += 1;
                job.pending = false;
                if job.phase < 3 {
                    self.catalog_refresh.job = Some(job);
                    return true;
                }
                self.finish_catalog(job);
                true
            }
            Err(error) => {
                self.connection.cancel_catalog();
                self.catalog_refresh.note = Some(format!("Catalog refresh failed: {error}"));
                true
            }
        }
    }

    fn finish_catalog(&mut self, mut job: Job) {
        if let Err(error) = self.install_catalog(&job.parts) {
            self.catalog_refresh.note = Some(format!("Catalog refresh failed: {error}"));
            return;
        }
        self.catalog_refresh.validated = true;
        let wanted = self.catalog_refresh.wanted.take();
        let agent = self
            .catalogs
            .agent()
            .cloned()
            .or_else(|| wanted.as_ref().and_then(|w| w.0.clone()));
        let model = self
            .catalogs
            .model()
            .cloned()
            .or_else(|| wanted.and_then(|w| w.1));
        let bound_session = self.catalog_refresh.binding.as_ref().is_some_and(|bound| {
            bound.project == job.project
                && self.selected.as_ref() == Some(&bound.session)
                && job.session.as_ref() == Some(&bound.session)
        });
        let kept_agent = agent.filter(|id| {
            self.catalogs.offers_agent(id) || (bound_session && self.saved_agent_offered(id))
        });
        self.catalogs.set_agent(kept_agent);
        self.catalogs.restore_enabled_model(model);
        let choice_error = if !bound_session && self.selected.is_none() {
            self.restore_or_default_fresh_choice()
        } else {
            None
        };
        self.catalog_refresh.note =
            choice_error.map(|error| format!("Catalog: previous choice unreadable; {error}"));
        if self
            .catalogs
            .launch_effort()
            .is_some_and(|effort| effort.session.is_some())
        {
            if let Err(error) = self.apply_launch_effort() {
                self.catalogs.clear_model();
                self.catalog_refresh.note =
                    Some(format!("Launch --reasoning-effort refused: {error}"));
                return;
            }
        }
        job.parts.choice = Choice::current(self);
        if let Some(root) = &self.catalog_refresh.root {
            if let Err(error) = disk::save(
                root,
                &job.project,
                &job.parts,
                self.bounds.max_response_bytes,
            ) {
                self.catalog_refresh.note = Some(format!("Catalog refreshed; {error}"));
            }
        }
    }
    fn restore_or_default_fresh_choice(&mut self) -> Option<CatalogCacheError> {
        let mut choice_error = None;
        let last_choice = match self
            .catalog_refresh
            .root
            .as_deref()
            .map(|root| disk::load_last_choice(root, self.bounds.max_response_bytes))
        {
            Some(Ok(choice)) => choice,
            Some(Err(error)) => {
                choice_error = Some(error);
                None
            }
            None => None,
        };
        if self.catalogs.agent().is_none() {
            let agent = last_choice
                .as_ref()
                .filter(|choice| self.catalogs.offers_agent(&choice.agent))
                .map(|choice| choice.agent.clone())
                .or_else(|| self.catalogs.preferred_default_agent());
            self.catalogs.set_agent(agent);
        }
        if self.catalogs.model().is_none() {
            let model = last_choice
                .as_ref()
                .and_then(|choice| {
                    self.catalogs.find_enabled_model_by_parts(
                        &choice.model,
                        &choice.provider,
                        choice.variant.as_ref(),
                    )
                })
                .or_else(|| {
                    self.catalogs
                        .default_model()
                        .and_then(|default| self.catalogs.find_enabled_model(default))
                })
                .or_else(|| self.catalogs.first_enabled_model());
            self.catalogs.restore_model(model);
        }
        choice_error
    }
}
