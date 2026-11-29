//! One atomic provider publication; accepted chains retain their old snapshot.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};

use grapt_provider::AttemptOpener;
use grapt_types::{ModelId, ProviderId, ResolvedModelTarget};

use super::provider_catalog::CatalogProjection;

pub(in crate::dogfood) struct Generation {
    pub catalog: Arc<CatalogProjection>,
    pub live: Option<Arc<LiveProviders>>,
}

#[derive(Clone)]
pub(in crate::dogfood) struct Publication(Arc<RwLock<Arc<Generation>>>);

impl std::fmt::Debug for Publication {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ProviderPublication(<generation>)")
    }
}

impl Publication {
    pub fn new(catalog: Arc<CatalogProjection>, live: Option<Arc<LiveProviders>>) -> Self {
        Self(Arc::new(RwLock::new(Arc::new(Generation {
            catalog,
            live,
        }))))
    }

    pub fn snapshot(&self) -> Arc<Generation> {
        match self.0.read() {
            Ok(current) => Arc::clone(&current),
            Err(poisoned) => Arc::clone(&poisoned.into_inner()),
        }
    }

    pub fn publish(&self, generation: Generation) {
        let mut current = match self.0.write() {
            Ok(current) => current,
            Err(poisoned) => poisoned.into_inner(),
        };
        *current = Arc::new(generation);
    }
}

impl Generation {
    pub(in crate::dogfood) fn disconnected(catalog: &CatalogProjection) -> Self {
        let mut catalog = catalog.clone();
        catalog.accounts.clear();
        catalog.protocols.clear();
        catalog.inventory = None;
        catalog.provider.clear();
        catalog.model.clear();
        catalog.default_effort = None;
        catalog.credential_record = None;
        Self {
            catalog: Arc::new(catalog),
            live: None,
        }
    }
}

pub(in crate::dogfood) struct LiveProviders {
    pub(in crate::dogfood) configured_provider: ProviderId,
    pub(in crate::dogfood) configured_model: ModelId,
    pub(in crate::dogfood) targets: Arc<PlatformTargets>,
    pub(in crate::dogfood) first_target: Mutex<Option<ResolvedModelTarget>>,
    pub(in crate::dogfood) openers: BTreeMap<ProviderId, Arc<AttemptOpener>>,
}

impl std::fmt::Debug for LiveProviders {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LiveProviders(<bound generation>)")
    }
}

impl LiveProviders {
    pub(in crate::dogfood) fn selection_or_configured(
        &self,
        selected: Option<&serde_json::Value>,
    ) -> serde_json::Value {
        selected.cloned().unwrap_or_else(|| {
            serde_json::json!({
                "providerID":self.configured_provider.as_str(), "id":self.configured_model.as_str(),
            })
        })
    }
}

#[allow(
    missing_debug_implementations,
    reason = "the platform target authority owns the live model registry"
)]
pub(crate) struct PlatformTargets(pub(crate) grapt_platform::ProviderTargetAuthority);
