//! Build a replacement before the sole provider publication changes.
use super::*;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ProviderGenerationError {
    #[error("{0}")]
    Components(#[from] grapt_platform::ConfigPublicationError),
    #[error("{0}")]
    Catalog(#[from] crate::providers::catalog::InvalidProductProjectError),
    #[error("{0}")]
    Context(#[from] crate::target_authority::TargetError),
    #[error("{0}")]
    Open(#[from] ExecutionRefusal),
}

impl LiveExecutor {
    pub(crate) fn provider_publication(&self) -> crate::providers::generation::Publication {
        self.location.providers.clone()
    }

    pub(crate) fn prepare_provider_generation(
        &self,
        inputs: grapt_platform::PreparedProviderInputs,
        endpoint: &LiveEndpoint,
        limits: ProductionProviderLimits,
    ) -> Result<crate::providers::generation::Generation, ProviderGenerationError> {
        let parts = inputs.into_components()?;
        let catalog = crate::application::CatalogProjection::production(
            &self.location.service_root,
            &parts.targets,
            &parts.credential,
            &parts.secondary_credentials,
        )
        .map_err(ProviderGenerationError::Catalog)?;
        let (bound, unbound) = parts.secondary_credentials.into_parts();
        let targets = PlatformTargets::new(parts.targets);
        targets.require_context()?;
        let mut histories = self
            .location
            .providers
            .snapshot()
            .live
            .as_ref()
            .map(|live| live.histories.clone())
            .unwrap_or_default();
        let https_proxy =
            crate::https_proxy::read(&self.location.service_root).map_err(|error| {
                ProviderGenerationError::Open(ExecutionRefusal::Compose(error.to_string()))
            })?;
        let (first, openers) = providers::open(
            &providers::Opening {
                targets: &targets.0,
                endpoint,
                limits,
                dispatch: self.dispatch.clone(),
                error_text: self.error_text.clone(),
                https_proxy: https_proxy.as_ref(),
                clock: Arc::clone(&self.clock) as Arc<dyn ClockAuthority + Send + Sync>,
                ephemeral: false,
            },
            parts.credential,
            bound,
            &mut histories,
        )?;
        let cached_catalog = catalog.cached_catalog.clone();
        Ok(crate::providers::generation::Generation {
            catalog,
            live: Some(Arc::new(LiveProviders::new(
                first,
                Arc::new(targets.served_by(&openers)),
                openers,
                unbound,
                histories,
                cached_catalog,
            ))),
        })
    }
}
