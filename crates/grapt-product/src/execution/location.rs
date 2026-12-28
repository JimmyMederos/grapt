use super::*;
use crate::target_authority::TargetError;
use grapt_extensions::CatalogSources;

use super::inbox_access::InboxAccessError;

#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionTargetError {
    #[error("{0}")]
    NoProvider(#[from] NoProvider),
    #[error("{0}")]
    Target(#[from] TargetError),
}

#[derive(Debug, thiserror::Error)]
pub(super) enum PreparationError {
    #[error("{0}")]
    Record(#[from] InboxAccessError<grapt_runtime::SessionPortError>),
    #[error("{0}")]
    Child(#[from] InboxAccessError<grapt_session::subagent::service::SubagentError>),
    #[error("{0}")]
    NoProvider(#[from] NoProvider),
    #[error("{0}")]
    Target(#[from] TargetError),
    #[error("{0}")]
    Ephemeral(#[from] super::ephemeral::EphemeralError),
    #[error("Session tool directory is unreadable: {0}")]
    ToolDirectory(#[source] std::io::Error),
    #[error("Session tool directory is not a directory")]
    NotDirectory,
    #[error("{0}")]
    Location(String),
    #[error("{0}")]
    SessionConfig(String),
    #[error("{0}")]
    Compaction(grapt_extensions::compaction_config::CompactionConfigError),
    #[error("{0}")]
    RequestSetting(#[from] RequestSettingError),
    #[error("{0}")]
    PromptCache(#[from] crate::prompt_cache_ttl::PromptCacheTtlError),
    #[error("{0}")]
    HttpsProxy(#[from] crate::https_proxy::HttpsProxyConfigError),
    #[error("{0}")]
    BackgroundTimeout(#[from] crate::background_timeout::BackgroundTimeoutError),
    #[error("{0}")]
    Agent(String),
    #[error("{0}")]
    Policy(#[source] crate::permission_preset::EffectivePolicyError),
}

impl std::fmt::Debug for LiveLocation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LiveLocation")
            .field("service_root", &self.service_root)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{}", grapt_extensions::refusal_text(&.0.source.to_string(), std::path::Path::new(&.0.path)))]
pub(crate) struct RequestSettingError(#[from] grapt_config::request_policy::InvalidRequestDocument);

pub(super) fn request_policy(
    sources: &CatalogSources,
    overrides: grapt_config::request_policy::RequestOverrides,
) -> Result<grapt_config::request_policy::RequestPolicy, RequestSettingError> {
    Ok(overrides.resolve(
        sources
            .documents
            .iter()
            .filter(|document| grapt_extensions::user_owned(document.origin))
            .map(|document| (document.source.as_str(), &document.value)),
    )?)
}

impl LiveLocation {
    pub(super) fn provider_snapshot(&self) -> Result<Arc<LiveProviders>, NoProvider> {
        self.providers
            .snapshot()
            .live
            .as_ref()
            .map(Arc::clone)
            .ok_or(NoProvider)
    }
    /// `session`'s location, resolved once for its directory and reused by
    /// every later turn there (SC-REL-11).
    pub(super) async fn resolved(
        &self,
        session: &SessionId,
    ) -> Result<Arc<crate::locations::ResolvedLocation>, PreparationError> {
        let directory = self
            .access
            .record(session)
            .await?
            .placement
            .directory()
            .to_owned();
        self.continuation
            .locations
            .resolve(session, &directory)
            .await
            .map_err(|error| PreparationError::Location(error.to_string()))
    }

    /// The prompt-cache lifetime `record`'s conversation runs with, under the
    /// configuration `sources` read at its directory.
    pub(super) fn conversation_cache(
        &self,
        sources: &CatalogSources,
        record: &grapt_session::SessionRecord,
    ) -> Result<grapt_types::PromptCacheTtl, crate::prompt_cache_ttl::PromptCacheTtlError> {
        crate::prompt_cache_ttl::for_session(sources, record, |id| {
            self.access.ancestor_blocking(id).map_err(|error| {
                crate::prompt_cache_ttl::PromptCacheTtlError::Lineage(error.into())
            })
        })
    }

    /// The background command lifetime `record`'s turns run with before any
    /// per-prompt CLI override.
    pub(super) fn background_lifetime(
        &self,
        sources: &CatalogSources,
        record: &grapt_session::SessionRecord,
    ) -> Result<
        crate::background_timeout::BackgroundLifetime,
        crate::background_timeout::BackgroundTimeoutError,
    > {
        let has_window = self.hub.windows().has_window(&record.session);
        crate::background_timeout::for_session(sources, record, has_window, |id| {
            self.background_ancestor(id)
        })
    }

    /// Whether a user follows `record`'s turns, rather than a headless run.
    pub(super) fn interactive(
        &self,
        record: &grapt_session::SessionRecord,
    ) -> Result<bool, crate::background_timeout::BackgroundTimeoutError> {
        let has_window = self.hub.windows().has_window(&record.session);
        let headless = crate::background_timeout::runs_headless(record, has_window, |id| {
            self.background_ancestor(id)
        })?;
        Ok(!self.ephemeral && !headless)
    }

    fn background_ancestor(
        &self,
        session: &SessionId,
    ) -> Result<grapt_session::SessionRecord, crate::background_timeout::BackgroundTimeoutError>
    {
        self.access.ancestor_blocking(session).map_err(|error| {
            crate::background_timeout::BackgroundTimeoutError::Lineage(error.into())
        })
    }

    /// The chain's synchronous refusals, in one place for both callers: a
    /// prompt checks them before it is acknowledged, so they still answer it
    /// as its refusal in their own words, and open_chain builds on what they
    /// return. Only MCP startup and planning come after the acknowledgement.
    /// They walk configuration and agent files, so the whole check runs with
    /// the scheduler core handed off.
    pub(super) fn preflight(&self, session: &SessionId) -> Result<Preflight, PreparationError> {
        crate::application::read_projection::blocking(|| self.preflight_checks(session))
    }

    fn validate_session_config(
        &self,
        session: &SessionId,
        record: &grapt_session::SessionRecord,
    ) -> Result<(), PreparationError> {
        let gateway = self.access.gateway();
        let selected = crate::application::read_projection::blocking(|| {
            crate::application::session_config::current_via_writer(&gateway, session)
        })
        .map_err(|error| PreparationError::SessionConfig(error.to_string()))?;
        if let Some(selected) = selected {
            crate::application::session_config::document(
                &selected.binding,
                session,
                Path::new(record.placement.directory()),
                &self.service_root,
            )
            .map_err(|error| PreparationError::SessionConfig(error.to_string()))?;
        }
        Ok(())
    }

    fn preflight_checks(&self, session: &SessionId) -> Result<Preflight, PreparationError> {
        let _batch = grapt_login::profile_security::ProtectionBatch::begin()
            .map_err(|error| PreparationError::SessionConfig(error.to_string()))?;
        let record = self.access.record_blocking(session)?;
        self.require_ephemeral_config(session, &record)?;
        self.validate_session_config(session, &record)?;
        // One snapshot of the configuration judges every check below; the
        // next preflight reads it again.
        let sources =
            CatalogSources::discover(&self.service_root, Path::new(record.placement.directory()))
                .map_err(|error| PreparationError::Compaction(error.into()))?;
        let compaction =
            grapt_extensions::compaction_config::CompactionSettings::from_sources(&sources)
                .map_err(PreparationError::Compaction)?;
        let conversation_cache = self.conversation_cache(&sources, &record)?;
        let _ = crate::https_proxy::read(&self.service_root)?;
        let background_lifetime = self.background_lifetime(&sources, &record)?;
        let agents = crate::agent_definitions::Catalog::from_sources(&sources)
            .map_err(|error| PreparationError::Agent(error.to_string()))?;
        let child = self.access.is_child_blocking(session)?;
        let agent_model = agents
            .selected_for(record.agent.as_deref().unwrap_or("default"), child)
            .map_err(|error| PreparationError::Agent(error.to_string()))?
            .map(|agent| agent.model())
            .transpose()
            .map_err(|error| PreparationError::Agent(error.to_string()))?
            .flatten();
        let providers = self.provider_snapshot()?;
        let request_policy = request_policy(&sources, providers.targets.0.request_overrides())?;
        let guard = self.providers.recovered_session(session).map_err(|()| {
            PreparationError::SessionConfig(
                "the connection sign-in guard is unavailable; choose a model with /model".into(),
            )
        })?;
        if let Some(guard) = guard {
            if record.model.as_ref() == Some(&guard.selection)
                && !providers.matches_sign_in(&guard.provider, &guard.stamp)
            {
                return Err(PreparationError::SessionConfig(
                    "the connection sign-in changed after child model recovery; choose a model with /model"
                        .into(),
                ));
            }
        }
        let history_began = || {
            let session = session.clone();
            self.access
                .read_blocking(move |inbox| {
                    Ok::<_, std::convert::Infallible>(crate::application::selection::history_began(
                        inbox.store(),
                        &session,
                    ))
                })
                .ok()
                .flatten()
        };
        let selection = providers.session_selection(
            record.model.as_ref(),
            agent_model.as_ref(),
            &history_began,
        );
        let targets = providers.targets.selected(&selection)?;
        let issued = targets.issue()?;
        let tool_root = std::fs::canonicalize(record.placement.directory())
            .map_err(PreparationError::ToolDirectory)?;
        if !tool_root.is_dir() {
            return Err(PreparationError::NotDirectory);
        }
        let policy = crate::agent_definitions::effective_policy_in(
            &self.service_root,
            &sources,
            &record,
            |id| {
                self.access
                    .ancestor_blocking(id)
                    .map_err(crate::permission_preset::EffectivePolicyError::ancestor)
            },
        )
        .map_err(PreparationError::Policy)?;
        Ok(Preflight {
            request_policy,
            providers,
            record,
            compaction,
            targets,
            issued,
            tool_root,
            policy,
            conversation_cache,
            background_lifetime,
        })
    }

    /// The target a Session with this selection runs its Steps on.
    pub(super) fn resolve_target(
        &self,
        selected: Option<&serde_json::Value>,
    ) -> Result<ResolvedModelTarget, SessionTargetError> {
        let providers = self.provider_snapshot()?;
        providers
            .targets
            .selected(&providers.selection_or_configured(selected))?
            .issue()
            .map_err(SessionTargetError::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repository_settings_cannot_select_or_refuse_a_request_policy(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let repo = root.path().join("project");
        let profile = root.path().join("service");
        std::fs::create_dir_all(repo.join(".grapt"))?;
        std::fs::create_dir_all(&profile)?;
        std::fs::write(
            profile.join("grapt.jsonc"),
            r#"{"tool_lens":"google","context_compiler":"on"}"#,
        )?;
        for raw in [
            r#"{"tool_lens":"off","context_compiler":"off"}"#,
            r#"{"tool_lens":true,"context_compiler":null}"#,
        ] {
            std::fs::write(repo.join("grapt.jsonc"), raw)?;
            std::fs::write(repo.join(".grapt/grapt.jsonc"), raw)?;
            let sources = CatalogSources::read(
                &repo,
                grapt_extensions::CatalogEnvironment::isolated(root.path()),
            )?;
            let policy = request_policy(&sources, Default::default())?;
            assert_eq!(policy.tool_lens.as_str(), "google");
            assert_eq!(policy.context_compiler.as_str(), "compiler");
        }
        Ok(())
    }
}
