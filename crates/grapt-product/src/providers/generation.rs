//! One atomic provider publication; accepted chains retain their old snapshot.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};

use grapt_provider::AttemptOpener;
use grapt_types::{ModelId, ProviderId, ResolvedModelTarget};

use super::catalog::CatalogProjection;

pub(crate) struct Generation {
    pub catalog: Arc<CatalogProjection>,
    pub live: Option<Arc<LiveProviders>>,
}

/// The current generation, and how many replacements are on their way.
#[derive(Clone)]
pub(crate) struct Publication {
    current: Arc<RwLock<Arc<Generation>>>,
    refreshing: Arc<tokio::sync::watch::Sender<usize>>,
}

/// A replacement generation is on its way until this drops.
pub(crate) struct RefreshInFlight(Arc<tokio::sync::watch::Sender<usize>>);

impl Drop for RefreshInFlight {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count = count.saturating_sub(1));
    }
}

impl std::fmt::Debug for Publication {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ProviderPublication(<generation>)")
    }
}

impl Publication {
    pub fn new(catalog: Arc<CatalogProjection>, live: Option<Arc<LiveProviders>>) -> Self {
        Self {
            current: Arc::new(RwLock::new(Arc::new(Generation { catalog, live }))),
            refreshing: Arc::new(tokio::sync::watch::Sender::new(0)),
        }
    }

    pub fn snapshot(&self) -> Arc<Generation> {
        match self.current.read() {
            Ok(current) => Arc::clone(&current),
            Err(poisoned) => Arc::clone(&poisoned.into_inner()),
        }
    }

    pub fn publish(&self, generation: Generation) {
        let mut current = match self.current.write() {
            Ok(current) => current,
            Err(poisoned) => poisoned.into_inner(),
        };
        *current = Arc::new(generation);
    }

    /// Announce a replacement generation that is on its way, such as one with
    /// newly discovered models, until the returned value drops.
    pub fn begin_refresh(&self) -> RefreshInFlight {
        self.refreshing.send_modify(|count| *count += 1);
        RefreshInFlight(Arc::clone(&self.refreshing))
    }

    /// Wait, at most `limit`, until no announced replacement is on its way.
    /// Callers read the generation again afterwards, so a replacement that is
    /// late or abandoned still ends in that generation's own answer.
    pub async fn settled(&self, limit: std::time::Duration) {
        let mut refreshing = self.refreshing.subscribe();
        let _ = tokio::time::timeout(limit, refreshing.wait_for(|count| *count == 0)).await;
    }
}

impl Generation {
    pub(crate) fn disconnected(catalog: &CatalogProjection) -> Self {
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

pub(crate) struct LiveProviders {
    pub(crate) configured_provider: ProviderId,
    pub(crate) configured_model: ModelId,
    pub(crate) targets: Arc<PlatformTargets>,
    pub(crate) first_target: Mutex<Option<ResolvedModelTarget>>,
    pub(crate) openers: BTreeMap<ProviderId, Arc<AttemptOpener>>,
}

impl std::fmt::Debug for LiveProviders {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LiveProviders(<bound generation>)")
    }
}

impl LiveProviders {
    pub(crate) fn selection_or_configured(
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

pub(crate) struct PlatformTargets(pub(crate) grapt_platform::ProviderTargetAuthority);

impl std::fmt::Debug for PlatformTargets {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PlatformTargets(<provider target authority>)")
    }
}
