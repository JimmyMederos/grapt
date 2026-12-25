//! Provider catalog data published alongside each live generation.
use std::sync::Arc;

use grapt_types::ProjectId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid product project")]
pub(crate) struct InvalidProductProjectError;

#[derive(Debug, Clone)]
pub(crate) struct CatalogProjection {
    pub(crate) accounts:
        std::collections::BTreeMap<grapt_types::ProviderId, grapt_types::AccountId>,
    pub(crate) protocols:
        std::collections::BTreeMap<grapt_types::ProviderId, grapt_provider::ProtocolFamily>,
    pub(crate) inventory: Option<Arc<grapt_platform::ModelInventory>>,
    /// The profile's refreshed models.dev catalog snapshot, read once per generation.
    pub(crate) cached_catalog: Option<Arc<grapt_connections::catalog::refresh::Cached>>,
    pub(crate) project: ProjectId,
    pub(crate) directory: String,
    pub(crate) provider: String,
    pub(crate) model: String,
    pub(crate) default_effort: Option<grapt_types::ModelVariantId>,
    pub(crate) credential_record: Option<String>,
    /// The service tier each provider's requests carry, for the providers
    /// whose account sends one; it decides the rates their calls bill at.
    pub(crate) service_tiers:
        std::collections::BTreeMap<grapt_types::ProviderId, grapt_types::service_tier::ServiceTier>,
    /// The additional accounts this generation started without. Their models
    /// stay listed, so the connection can be repaired, but are not enabled.
    pub(crate) unavailable:
        std::collections::BTreeMap<grapt_types::ProviderId, Arc<std::sync::atomic::AtomicBool>>,
}

impl CatalogProjection {
    pub(crate) fn production(
        root: &std::path::Path,
        targets: &grapt_platform::ProviderTargetAuthority,
        credential: &grapt_platform::CredentialAuthority,
        secondary: &grapt_platform::SecondaryAccounts,
    ) -> Result<Arc<Self>, InvalidProductProjectError> {
        Ok(Arc::new(Self {
            unavailable: secondary.availability(),
            accounts: targets
                .accounts()
                .map(|(provider, account)| (provider.clone(), account.clone()))
                .collect(),
            protocols: targets
                .accounts()
                .filter_map(|(provider, _)| {
                    targets
                        .protocol_family_for(provider)
                        .map(|family| (provider.clone(), family))
                })
                .collect(),
            project: grapt_types::ProjectId::new("prj_dogfood1")
                .ok_or(InvalidProductProjectError)?,
            directory: root.to_string_lossy().into_owned(),
            inventory: targets.inventory(),
            cached_catalog: grapt_connections::catalog::refresh::Cached::read(root)
                .ok()
                .flatten()
                .map(Arc::new),
            provider: targets.provider().as_str().to_owned(),
            model: targets.model().as_str().to_owned(),
            default_effort: targets.default_effort(),
            credential_record: Some(credential.record().as_str().to_owned()),
            service_tiers: targets
                .service_tier()
                .map(|tier| {
                    targets
                        .accounts()
                        .filter(|(provider, _)| targets.supports_service_tier_for(provider))
                        .map(|(provider, _)| (provider.clone(), tier))
                        .collect()
                })
                .unwrap_or_default(),
        }))
    }
}
