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

/// Provenance tying a child session's auto-recovered model selection to the
/// exact sign-in that authorized recovery, enforced atomically when execution
/// snapshots its provider generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecoveredSessionGuard {
    pub(crate) provider: ProviderId,
    pub(crate) stamp: grapt_platform::SignInStamp,
    pub(crate) selection: serde_json::Value,
}

/// The current generation, and how many replacements are on their way.
#[derive(Clone)]
pub(crate) struct Publication {
    current: Arc<RwLock<Arc<Generation>>>,
    refreshing: Arc<tokio::sync::watch::Sender<usize>>,
    recovered_sessions: Arc<RwLock<BTreeMap<grapt_types::SessionId, RecoveredSessionGuard>>>,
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
            recovered_sessions: Arc::new(RwLock::new(BTreeMap::new())),
        }
    }

    pub(crate) fn bind_recovered_session(
        &self,
        session: grapt_types::SessionId,
        guard: RecoveredSessionGuard,
    ) -> bool {
        if let Ok(mut map) = self.recovered_sessions.write() {
            map.insert(session, guard);
            true
        } else {
            false
        }
    }

    pub(crate) fn recovered_session(
        &self,
        session: &grapt_types::SessionId,
    ) -> Result<Option<RecoveredSessionGuard>, ()> {
        self.recovered_sessions
            .read()
            .map(|map| map.get(session).cloned())
            .map_err(|_| ())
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
    /// The variables these accounts read their keys from.
    pub(crate) fn credential_environment(&self) -> Vec<String> {
        self.live
            .iter()
            .flat_map(|live| live.targets.0.credential_environment_names())
            .map(str::to_owned)
            .collect()
    }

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

/// What a selection that would recover carries: what decides whether it may.
#[derive(Clone, Copy)]
pub(crate) enum SelectionOrigin<'a> {
    /// A child Session that starts with no conversation, inherited or its
    /// own: a subagent that does not fork its parent's history.
    Fresh,
    /// A Session, or a child forking one, whose conversation began when this
    /// reads, if known. Saved, agent-pinned and inherited models alike.
    History(&'a dyn Fn() -> Option<i64>),
}

/// Whether a conversation that began at `began` may move onto a sign-in
/// published at `signed_in`. Only strictly later: the boundary is read after
/// publication, so a conversation from the same millisecond, or one whose
/// start or sign-in is unknown, may have begun under the previous sign-in.
pub(crate) fn began_after_sign_in(began: Option<i64>, signed_in: Option<i64>) -> bool {
    matches!((began, signed_in), (Some(began), Some(signed_in)) if began > signed_in)
}

pub(crate) struct LiveProviders {
    pub(crate) histories: RenewalHistories,
    pub(crate) configured_provider: ProviderId,
    pub(crate) configured_model: ModelId,
    pub(crate) targets: Arc<PlatformTargets>,
    pub(crate) first_target: Mutex<Option<ResolvedModelTarget>>,
    pub(crate) openers: BTreeMap<ProviderId, Arc<AttemptOpener>>,
    /// The profile's refreshed models.dev catalog snapshot for this generation.
    pub(crate) cached_catalog: Option<Arc<grapt_connections::catalog::refresh::Cached>>,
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
        cached_catalog: Option<Arc<grapt_connections::catalog::refresh::Cached>>,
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
            cached_catalog,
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
    /// An expired access token stays: a hop renews it. A hop whose renewal
    /// fails, including a recorded grant refusal, moves on to the next target.
    pub(crate) fn fallback_chain(&self) -> grapt_config::fallback::FallbackChain {
        self.targets
            .0
            .fallback_chain()
            .retaining(|provider| self.unbound(provider).is_none())
    }

    /// The model a Session runs: its saved selection, else its agent's pinned
    /// model, else the configured default. A saved or pinned model recovers
    /// only when the Session's history, read by `history_began` if it must
    /// be, began after its connection's current sign-in: a pinned model
    /// carries the Session's conversation exactly as a saved one does.
    pub(crate) fn session_selection(
        &self,
        saved: Option<&serde_json::Value>,
        agent: Option<&serde_json::Value>,
        history_began: &dyn Fn() -> Option<i64>,
    ) -> serde_json::Value {
        match saved.or(agent) {
            Some(model) => self.recovered(model, SelectionOrigin::History(history_began)),
            None => self.selection_or_configured(None),
        }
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

    /// `selected`, or the same connection's default when a refresh of that
    /// connection's listing retired it and `origin` lets it move.
    pub(crate) fn recovered(
        &self,
        selected: &serde_json::Value,
        origin: SelectionOrigin<'_>,
    ) -> serde_json::Value {
        self.recovered_with_stamp(selected, origin).0
    }

    /// Like [`Self::recovered`], also returning the exact sign-in stamp that
    /// authorized a `History` recovery so callers can bind admission and
    /// dispatch to the same account.
    pub(crate) fn recovered_with_stamp(
        &self,
        selected: &serde_json::Value,
        origin: SelectionOrigin<'_>,
    ) -> (
        serde_json::Value,
        Option<(ProviderId, grapt_platform::SignInStamp)>,
    ) {
        let is_history = matches!(origin, SelectionOrigin::History(_));
        let Some((provider, model, stamp)) = self.replacement_for_missing(selected, origin) else {
            return (selected.clone(), None);
        };
        grapt_extensions::server_log::warn(format_args!(
            "grapt: the saved model is no longer listed. Using {}/{} on the same connection. Choose another model with /model.",
            provider.as_str(), model.as_str(),
        ));
        let guard = is_history.then_some((provider.clone(), stamp));
        (
            serde_json::json!({"providerID": provider.as_str(), "id": model.as_str()}),
            guard,
        )
    }

    pub(crate) fn matches_sign_in(
        &self,
        provider: &ProviderId,
        stamp: &grapt_platform::SignInStamp,
    ) -> bool {
        self.targets
            .0
            .inventory()
            .is_some_and(|inventory| inventory.sign_in_stamp(provider) == Some(stamp))
    }

    /// A saved selection can outlive a listing. Keep explicit selection
    /// validation strict, including variants of models that are still listed.
    ///
    /// A selection names a connection, not the account behind it, and a
    /// connection can be signed in again to another account. Recover only a
    /// model that this sign-in's own listing offered before a refresh
    /// removed it; any other unlisted model is refused as before. A Session's
    /// selection moves only when its whole history began strictly after this
    /// sign-in was published, so no conversation from an earlier account ever
    /// reaches this one. Both facts come from the connection store's own
    /// record, never from a listing.
    fn replacement_for_missing(
        &self,
        saved: &serde_json::Value,
        origin: SelectionOrigin<'_>,
    ) -> Option<(ProviderId, ModelId, grapt_platform::SignInStamp)> {
        let provider = ProviderId::new(saved.get("providerID")?.as_str()?)?;
        let model = ModelId::new(saved.get("id")?.as_str()?)?;
        let inventory = self.targets.0.inventory()?;
        if !inventory.retired_by_refresh(&provider, &model)
            || inventory
                .available_for(&provider)
                .any(|row| row.id() == &model)
            || !self.openers.contains_key(&provider)
        {
            return None;
        }
        // Never move a saved conversation to a different connection. A
        // secondary has no configured default, so use its first issuable model.
        let replacement = if provider == self.configured_provider {
            self.configured_model.clone()
        } else {
            inventory
                .available_for(&provider)
                .find(|row| row.context().is_some())?
                .id()
                .clone()
        };
        let stamp = inventory.sign_in_stamp(&provider)?.clone();
        if let SelectionOrigin::History(history_began) = origin {
            // Read last: only a selection that would otherwise move pays for it.
            if !began_after_sign_in(history_began(), Some(stamp.signed_in_at_ms)) {
                return None;
            }
        }
        Some((provider, replacement, stamp))
    }
}

/// The issuing authority, and where each provider's opener sends its attempts.
pub(crate) struct PlatformTargets(
    pub(crate) grapt_platform::ProviderTargetAuthority,
    BTreeMap<ProviderId, grapt_provider::ProviderEndpoint>,
);

impl PlatformTargets {
    pub(crate) fn new(authority: grapt_platform::ProviderTargetAuthority) -> Self {
        Self(authority, BTreeMap::new())
    }

    /// These targets, served by `openers`.
    pub(crate) fn served_by(mut self, openers: &BTreeMap<ProviderId, Arc<AttemptOpener>>) -> Self {
        let endpoints = openers.iter();
        self.1 = endpoints
            .filter_map(|(provider, opener)| Some((provider.clone(), opener.endpoint()?)))
            .collect();
        self
    }

    pub(crate) fn endpoint_of(
        &self,
        provider: &ProviderId,
    ) -> Option<grapt_provider::ProviderEndpoint> {
        self.1.get(provider).cloned()
    }
}

impl std::fmt::Debug for PlatformTargets {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PlatformTargets(<provider target authority>)")
    }
}
