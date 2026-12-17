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

/// Only the current generation's configured accounts are retained. A new
/// identity gets an independent history even when it reuses a provider id.
#[derive(Clone, Default)]
pub(crate) struct RenewalHistories(BTreeMap<ProviderId, AccountHistory>);

#[derive(Clone)]
struct AccountHistory {
    account: grapt_types::AccountId,
    version: grapt_types::CredentialVersion,
    history: grapt_login::renewal::RenewalHistory,
}

impl RenewalHistories {
    pub(crate) fn for_grant(
        &mut self,
        provider: &ProviderId,
        account: &grapt_types::AccountId,
        version: &grapt_types::CredentialVersion,
    ) -> grapt_login::renewal::RenewalHistory {
        if let Some(previous) = self.0.get(provider) {
            if &previous.account == account && &previous.version == version {
                return previous.history.clone();
            }
        }
        let history = grapt_login::renewal::RenewalHistory::default();
        self.0.insert(
            provider.clone(),
            AccountHistory {
                account: account.clone(),
                version: version.clone(),
                history: history.clone(),
            },
        );
        history
    }

    pub(crate) fn for_target(
        &mut self,
        target: &ResolvedModelTarget,
    ) -> grapt_login::renewal::RenewalHistory {
        self.for_grant(
            target.provider(),
            target.account(),
            target.credential_version(),
        )
    }
}

pub(crate) struct LiveProviders {
    pub(crate) histories: RenewalHistories,
    pub(crate) configured_provider: ProviderId,
    pub(crate) configured_model: ModelId,
    pub(crate) targets: Arc<PlatformTargets>,
    pub(crate) first_target: Mutex<Option<ResolvedModelTarget>>,
    pub(crate) openers: BTreeMap<ProviderId, Arc<AttemptOpener>>,
    /// Additional accounts this generation started without, and why.
    unbound: Vec<grapt_platform::UnboundAccount>,
}

impl std::fmt::Debug for LiveProviders {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LiveProviders(<bound generation>)")
    }
}

impl LiveProviders {
    /// One generation's live providers. Each additional account it started
    /// without is named in the server log once, with its recovery.
    pub(crate) fn new(
        first: ResolvedModelTarget,
        targets: Arc<PlatformTargets>,
        openers: BTreeMap<ProviderId, Arc<AttemptOpener>>,
        unbound: Vec<grapt_platform::UnboundAccount>,
        mut histories: RenewalHistories,
    ) -> Self {
        histories.0.retain(|id, _| openers.contains_key(id));
        for account in &unbound {
            grapt_extensions::server_log::warn(account);
        }
        Self {
            histories,
            configured_provider: first.provider().clone(),
            configured_model: first.model().clone(),
            targets,
            first_target: Mutex::new(Some(first)),
            openers,
            unbound,
        }
    }

    fn unbound(&self, provider: &ProviderId) -> Option<&grapt_platform::UnboundAccount> {
        self.unbound
            .iter()
            .find(|account| account.provider() == provider)
    }

    /// Why `provider` has no opener: the account it was left without, named
    /// with its recovery, or a provider this generation never configured.
    pub(crate) fn absent_opener(&self, provider: &ProviderId) -> String {
        self.unbound(provider).map_or_else(
            || "selected provider opener absent".to_owned(),
            ToString::to_string,
        )
    }

    /// The profile's fallback order without the accounts this generation
    /// started without; every remaining target must still have an opener.
    pub(crate) fn fallback_chain(&self) -> grapt_config::fallback::FallbackChain {
        self.targets
            .0
            .fallback_chain()
            .retaining(|provider| self.unbound(provider).is_none())
    }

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
