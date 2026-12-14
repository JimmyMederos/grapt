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
        }
        let aliased = display_aliases(aliases, &codex_connections, providers, &projected)?;
        projected.extend(aliased);
        Ok(Self {
            providers: projected.into_iter().collect(),
            connected,
            available,
        })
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
