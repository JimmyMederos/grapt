//! Build a replacement before the sole provider publication changes.
use super::*;

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum ProviderGenerationError {
    #[error("{0}")]
    Components(#[from] grapt_platform::ConfigPublicationError),
    #[error("{0}")]
    Catalog(String),
    #[error("{0}")]
    Context(#[from] crate::dogfood::production::TargetError),
    #[error("{0}")]
    Open(#[from] ExecutionRefusal),
}

impl LiveExecutor {
    pub(in crate::dogfood) fn provider_publication(
        &self,
    ) -> crate::providers::generation::Publication {
        self.location.providers.clone()
    }

    pub(in crate::dogfood) fn prepare_provider_generation(
        &self,
        inputs: grapt_platform::PreparedProviderInputs,
        endpoint: &LiveEndpoint,
        limits: ProductionProviderLimits,
    ) -> Result<crate::providers::generation::Generation, ProviderGenerationError> {
        let parts = inputs.into_components()?;
        let catalog = super::super::CatalogProjection::production(
            &self.location.service_root,
            &parts.targets,
            &parts.credential,
        )
        .map_err(ProviderGenerationError::Catalog)?;
        let targets = Arc::new(PlatformTargets(parts.targets));
        targets.require_context()?;
        let (first, openers) = providers::open(
            &targets.0,
            parts.credential,
            parts.secondary_credentials,
            endpoint,
            limits,
            self.dispatch.clone(),
            self.error_text.clone(),
            Arc::clone(&self.clock) as Arc<dyn ClockAuthority + Send + Sync>,
        )?;
        Ok(crate::providers::generation::Generation {
            catalog,
            live: Some(Arc::new(LiveProviders {
                configured_provider: first.provider().clone(),
                configured_model: first.model().clone(),
                targets,
                first_target: Mutex::new(Some(first)),
                openers,
            })),
        })
    }
}
