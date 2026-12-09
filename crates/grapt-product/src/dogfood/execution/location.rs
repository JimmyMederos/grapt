use super::*;
use crate::dogfood::production::TargetError;

use super::inbox_access::InboxAccessError;

#[derive(Debug, thiserror::Error)]
#[error("connect a provider before starting execution")]
pub(in crate::dogfood) struct NoProvider;

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum SessionTargetError {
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
    Compaction(String),
    #[error("{0}")]
    Agent(String),
    #[error("{0}")]
    Policy(#[source] crate::dogfood::permission_preset::EffectivePolicyError),
}

/// The key a Session's MCP connections are held under.
///
/// ONE DERIVATION, used by publication, the execution-budget lookup and
/// dispatch. They previously derived it separately and disagreed: publication
/// used the placement directory and dispatch canonicalized it, which on
/// Windows is a verbatim path that never matches. A helper is not decoration
/// here -- it is what makes the three sites incapable of drifting apart again.
///
/// It is NOT a normalisation. The placement directory is the Session's own
/// recorded identity and is carried through unmodified; anything else would
/// change what an approval binds.
pub(super) fn registry_location(placement: &grapt_types::LocationRef) -> String {
    placement.directory().to_owned()
}

impl std::fmt::Debug for LiveLocation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LiveLocation")
            .field("service_root", &self.service_root)
            .finish_non_exhaustive()
    }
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
    ) -> Result<Arc<crate::dogfood::locations::ResolvedLocation>, PreparationError> {
        let directory = self
            .access
            .record(session)
            .await?
            .placement
            .directory()
            .to_owned();
        self.locations
            .resolve(session, &directory)
            .await
            .map_err(PreparationError::Location)
    }

    /// The chain's synchronous refusals, in one place for both callers: a
    /// prompt checks them before it is acknowledged, so they still answer it
    /// as its refusal in their own words, and open_chain builds on what they
    /// return. Only MCP startup and planning come after the acknowledgement.
    pub(super) fn preflight(&self, session: &SessionId) -> Result<Preflight, PreparationError> {
        let record = self.access.record_blocking(session)?;
        self.require_ephemeral_config(session, &record)?;
        let gateway = self.access.gateway();
        let selected = super::super::read_projection::blocking(|| {
            super::super::session_config::current_via_writer(&gateway, session)
        })
        .map_err(PreparationError::SessionConfig)?;
        if let Some(selected) = selected {
            super::super::session_config::document(
                &selected.binding,
                session,
                Path::new(record.placement.directory()),
                &self.service_root,
            )
            .map_err(PreparationError::SessionConfig)?;
        }
        let compaction = super::super::compaction_config::CompactionSettings::read(
            &self.service_root,
            Path::new(record.placement.directory()),
        )
        .map_err(PreparationError::Compaction)?;
        let agents = super::super::agent_definitions::Catalog::read(
            &self.service_root,
            Path::new(record.placement.directory()),
        )
        .map_err(PreparationError::Agent)?;
        let child = self.access.is_child_blocking(session)?;
        let agent_model = agents
            .selected_for(record.agent.as_deref().unwrap_or("default"), child)
            .map_err(PreparationError::Agent)?
            .map(|agent| agent.model())
            .transpose()
            .map_err(PreparationError::Agent)?
            .flatten();
        let providers = self.provider_snapshot()?;
        let selection = record.model.as_ref().or(agent_model.as_ref()).cloned()
            .unwrap_or_else(|| serde_json::json!({"providerID":providers.configured_provider.as_str(),"id":providers.configured_model.as_str()}));
        let targets = providers.targets.selected(&selection)?;
        let issued = targets.issue()?;
        let tool_root = std::fs::canonicalize(record.placement.directory())
            .map_err(PreparationError::ToolDirectory)?;
        if !tool_root.is_dir() {
            return Err(PreparationError::NotDirectory);
        }
        let policy =
            super::super::permission_preset::effective(&self.service_root, &record, |id| {
                self.access
                    .record_blocking(id)
                    .map_err(crate::dogfood::permission_preset::EffectivePolicyError::ancestor)
            })
            .map_err(PreparationError::Policy)?;
        Ok(Preflight {
            providers,
            record,
            compaction,
            targets,
            issued,
            tool_root,
            policy,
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
