//! Compose connection-owned listings with catalog-owned model metadata, and
//! the table of catalog pairs the platform composes.
use super::*;

/// A catalog source the platform composes: the provider id and protocol
/// family it serves, and the shape of that account's discovery snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComposedCatalog {
    pub provider: &'static str,
    pub source: &'static str,
    pub family: &'static str,
    pub(crate) shape: DiscoveryShape,
}

/// Every composed catalog pair (J01): the single source for composition and,
/// through [`composed_catalogs_advice`], for its refusal text.
pub const COMPOSED_CATALOGS: [ComposedCatalog; 3] = [
    ComposedCatalog {
        provider: "openai",
        source: "models.dev-chatgpt",
        family: "chatgpt-codex",
        shape: DiscoveryShape::Codex,
    },
    ComposedCatalog {
        provider: "anthropic",
        source: "models.dev-anthropic",
        family: "anthropic-messages",
        shape: DiscoveryShape::ProviderList,
    },
    ComposedCatalog {
        provider: "openai",
        source: "models.dev-openai",
        family: "openai-responses",
        shape: DiscoveryShape::ProviderList,
    },
];

/// What a composition refusal advises: every [`COMPOSED_CATALOGS`] row, read
/// from the table itself so the advice cannot drift from what composes. It
/// quotes no configured value, so the terminal can show it; its length is
/// bounded by the table's fixed size.
pub fn composed_catalogs_advice() -> String {
    let pairs: Vec<String> = COMPOSED_CATALOGS
        .iter()
        .map(|pair| {
            format!(
                "provider id {:?} with catalog source {:?} (protocol family {})",
                pair.provider, pair.source, pair.family
            )
        })
        .collect();
    format!(
        "composed pairs: {}; use one of those, or remove catalog.source and declare your models in provider.variants",
        pairs.join(", ")
    )
}

impl ModelInventory {
    pub(super) fn compose_with_aliases(
        mut public: Value,
        mut accounts: Vec<(ProviderId, Value, Metadata, DiscoveryShape)>,
        window: Option<u64>,
        aliases: &BTreeMap<ProviderId, CatalogAlias>,
        refreshed: BTreeMap<String, serde_json::Map<String, Value>>,
        recorded: &BTreeMap<ProviderId, (SignInStamp, grapt_connections::store::SignIn)>,
    ) -> Result<Self, InventoryError> {
        check_account_count(accounts.len())?;
        // A profile's catalog is written once; newer public records still
        // describe models its providers have started listing since.
        grapt_connections::catalog::merge_supplement(&mut public)?;
        use grapt_types::ClockAuthority;
        let now = grapt_store::SystemClock.now().as_millis();
        for (provider, listing, metadata, shape) in &mut accounts {
            let catalog = aliases
                .get(provider)
                .map_or(&*provider, |alias| &alias.provider);
            if catalog.as_str() == "openai"
                && *metadata == Metadata::CatalogOrListing
                && *shape == DiscoveryShape::Codex
            {
                chatgpt_window::prepare(listing, now, window)?;
            }
        }
        let providers = public.as_object().ok_or(InventoryError::CatalogNotObject)?;
        if providers.is_empty() || providers.len() > MAX_PROVIDERS {
            return Err(InventoryError::OutsideBound("model catalog provider count"));
        }
        let mut count = 0usize;
        for (id, row) in providers {
            if row.get("id").and_then(Value::as_str) != Some(id.as_str()) {
                return Err(InventoryError::ProviderIdentityDisagrees { id: id.clone() });
            }
            let models = row
                .get("models")
                .and_then(Value::as_object)
                .ok_or_else(|| InventoryError::ProviderWithoutModels { id: id.clone() })?;
            count = count.saturating_add(models.len());
            if count > MAX_MODELS {
                return Err(InventoryError::ExceedsBound {
                    what: "model catalog",
                    bound: "its model bound",
                });
            }
        }
        let mut projected = providers.clone();
        for (provider, added) in refreshed {
            let models = projected
                .get_mut(&provider)
                .and_then(|row| row["models"].as_object_mut())
                .ok_or(InventoryError::AbsentFromCatalog("refreshed provider"))?;
            models.extend(added);
        }
        let mut codex_connections = BTreeSet::new();
        let mut connected: Vec<ProviderId> = Vec::with_capacity(accounts.len());
        let mut available = Vec::new();
        let mut sign_ins = SignIns::default();
        for (provider, account, metadata, shape) in &accounts {
            if connected.contains(provider) {
                return Err(InventoryError::DuplicateProviderClaim(provider.clone()));
            }
            connected.push(provider.clone());
            let catalog = aliases
                .get(provider)
                .map_or(provider, |alias| &alias.provider);
            let catalogs = if *shape == DiscoveryShape::Codex {
                codex_connections.insert(provider.as_str());
                providers
            } else {
                &projected
            };
            let models = catalogs
                .get(catalog.as_str())
                .and_then(|row| row.get("models"))
                .and_then(Value::as_object)
                .ok_or(InventoryError::AbsentFromCatalog("connected provider"))?;
            let first = available.len();
            match shape {
                DiscoveryShape::Codex => {
                    Self::admit_account(catalog, models, account, *metadata, &mut available)?
                }
                DiscoveryShape::ProviderListOrLegacyCodex
                    if account.get("data").is_none()
                        && (account.is_array() || account.get("models").is_some()) =>
                {
                    Self::admit_account(catalog, models, account, *metadata, &mut available)?
                }
                DiscoveryShape::ProviderList | DiscoveryShape::ProviderListOrLegacyCodex => {
                    Self::admit_listing(catalog, models, account, &mut available)?
                }
            }
            // Catalog identity determines metadata and provider-specific model
            // capabilities. Issuance and session selection always use the
            // connection that supplied this listing.
            for row in &mut available[first..] {
                row.provider = provider.clone();
            }
            if let Some((stamp, sign_in)) = recorded
                .get(provider)
                .filter(|_| *shape == DiscoveryShape::Codex)
            {
                sign_ins.record(provider, stamp, sign_in, &available[first..]);
            }
        }
        let aliased = display_aliases(aliases, &codex_connections, providers, &projected)?;
        projected.extend(aliased);
        Ok(Self {
            providers: projected.into_iter().collect(),
            connected,
            available,
            sign_ins,
        })
    }
}

impl ModelInventory {
    /// Whether `model` was offered by an earlier listing of this same
    /// connection's sign-in, and a refresh then removed it. A new sign-in,
    /// including one to another account, retires nothing, and a connection
    /// with no store-owned record of its sign-in retires nothing either.
    pub fn retired_by_refresh(&self, provider: &ProviderId, model: &ModelId) -> bool {
        self.sign_ins
            .retired
            .contains(&(provider.clone(), model.clone()))
    }

    /// The exact account, credential version and publication timestamp of
    /// `provider`'s current recorded sign-in.
    pub fn sign_in_stamp(&self, provider: &ProviderId) -> Option<&SignInStamp> {
        self.sign_ins.stamps.get(provider)
    }
}

/// The account-bound provenance of one connection's current recorded sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignInStamp {
    pub account: AccountId,
    pub version: CredentialVersion,
    pub signed_in_at_ms: i64,
}

/// What the connection store itself recorded about each ChatGPT
/// connection's current sign-in. Never read from a listing: whatever a stored
/// or fetched listing says about either fact is ignored.
#[derive(Debug, Clone, Default)]
pub(crate) struct SignIns {
    /// Models an earlier listing of a connection's current sign-in offered
    /// and its current one no longer does; never a model it still offers.
    pub(super) retired: BTreeSet<(ProviderId, ModelId)>,
    /// Account-bound provenance for each connection's current sign-in.
    pub(super) stamps: BTreeMap<ProviderId, SignInStamp>,
}

/// Each ChatGPT account's store-owned sign-in record, read once and only when
/// one is configured. A record for another account or credential version is
/// not this sign-in's, and reads as none.
pub(super) fn recorded_sign_ins(
    root: &Path,
    accounts: &[InventoryAccount],
) -> BTreeMap<ProviderId, (SignInStamp, grapt_connections::store::SignIn)> {
    if accounts.iter().all(|account| account.sign_in.is_none())
        || accounts.iter().any(|account| {
            account
                .discovery
                .eq_ignore_ascii_case(grapt_connections::store::SIGN_INS)
        })
    {
        return BTreeMap::new();
    }
    let recorded = grapt_connections::store::SignIns::read(root);
    accounts
        .iter()
        .filter_map(|account| {
            let (owner, version) = account.sign_in.as_ref()?;
            let sign_in = recorded.current(&account.provider, owner, version)?;
            let stamp = SignInStamp {
                account: owner.clone(),
                version: version.clone(),
                signed_in_at_ms: sign_in.signed_in_at_ms,
            };
            Some((account.provider.clone(), (stamp, sign_in)))
        })
        .collect()
}

impl SignIns {
    /// Record what the store says about a connection's current sign-in: when
    /// it was published, and the models a refresh retired, bounded and never
    /// one its listing still offers. The listing itself is never consulted.
    fn record(
        &mut self,
        provider: &ProviderId,
        stamp: &SignInStamp,
        sign_in: &grapt_connections::store::SignIn,
        offered: &[ConnectedModel],
    ) {
        let offered: BTreeSet<&str> = offered.iter().map(|row| row.id.as_str()).collect();
        let retired = sign_in
            .retired
            .iter()
            .map(String::as_str)
            .filter(|slug| !offered.contains(slug))
            .take(MAX_ACCOUNT_MODELS)
            .filter_map(ModelId::new)
            .map(|model| (provider.clone(), model));
        self.retired.extend(retired);
        self.stamps.insert(provider.clone(), stamp.clone());
    }
}

/// Build display aliases after metadata lookup so a connection's name
/// cannot alter the catalog used by another connection.
fn display_aliases(
    aliases: &BTreeMap<ProviderId, CatalogAlias>,
    codex_connections: &BTreeSet<&str>,
    profile: &serde_json::Map<String, Value>,
    refreshed: &serde_json::Map<String, Value>,
) -> Result<Vec<(String, Value)>, InventoryError> {
    let mut rows = Vec::with_capacity(aliases.len());
    for (connection, alias) in aliases {
        let catalogs = if codex_connections.contains(connection.as_str()) {
            profile
        } else {
            refreshed
        };
        let mut row = catalogs
            .get(alias.provider.as_str())
            .ok_or(InventoryError::AliasCatalogProviderAbsent)?
            .clone();
        row["id"] = connection.as_str().into();
        if let Some(label) = &alias.label {
            if label.is_empty() || label.len() > 256 || label.chars().any(char::is_control) {
                return Err(InventoryError::Invalid("connection label"));
            }
            row["name"] = label.as_str().into();
        }
        rows.push((connection.as_str().to_owned(), row));
    }
    Ok(rows)
}
