//! Records from the profile's refreshed public catalog, admitted under the
//! inventory's own record rules. The cache only adds to what the profile
//! already describes, and never blocks the inventory: an unusable cache, or one
//! that would take the catalog past the inventory's bound, adds nothing. Why it
//! adds less than it holds is reported once per service start through
//! [`ModelInventory::refreshed_catalog_notices`], never per inventory load.
use super::*;
use grapt_connections::catalog::refresh::{Cached, CACHE_FILE};

/// The cache's usable records that the profile's catalog lacks.
struct Refreshed {
    /// Absent records a model list can use, by catalog provider.
    added: BTreeMap<String, serde_json::Map<String, Value>>,
    /// Absent records a model list could not use, left out.
    refused: usize,
}

impl ModelInventory {
    /// A change anywhere in the profile can move the entire cache across
    /// the inventory bound. Compare both caches against one profile read,
    /// using the same admission rules without retaining any model records.
    pub fn refresh_bound_changed<'a>(
        root: &Path,
        previous: &Cached,
        fetched: &Cached,
        catalog_providers: impl Iterator<Item = &'a str>,
    ) -> Result<bool, InventoryError> {
        let bytes = catalog::optional_bytes(root)?;
        let public = catalog::for_listings(bytes.as_deref(), catalog_providers)?;
        let within_bound = |cache| match Self::refreshed(cache, &public, &BTreeSet::new()) {
            Ok(_) => Ok(true),
            Err(InventoryError::RefreshedBound { .. }) => Ok(false),
            Err(error) => Err(error),
        };
        Ok(within_bound(previous)? != within_bound(fetched)?)
    }

    /// Return refreshed records for connected provider-listing accounts.
    pub(super) fn refreshed_listings(
        root: &Path,
        public: &ProfileCatalog<'_>,
        accounts: &[InventoryAccount],
    ) -> BTreeMap<String, serde_json::Map<String, Value>> {
        let listing_providers: BTreeSet<&str> = accounts
            .iter()
            .filter(|account| account.shape != DiscoveryShape::Codex)
            .map(|account| account.catalog_provider.as_str())
            .collect();
        if listing_providers.is_empty() {
            return BTreeMap::new();
        }
        let Ok(Some(cached)) = Cached::read(root) else {
            return BTreeMap::new();
        };
        Self::refreshed(&cached, public, &listing_providers)
            .map(|refreshed| refreshed.added)
            .unwrap_or_default()
    }

    /// Why the profile's refreshed catalog adds less than it holds, for the
    /// service's diagnostics. An absent cache, or a profile catalog its own
    /// load refuses, yields none.
    pub fn refreshed_catalog_notices(root: &Path) -> Vec<String> {
        let Some(cached) = Cached::read(root).transpose() else {
            return Vec::new();
        };
        let Ok(bytes) = catalog::read_bytes(root, catalog::FILE) else {
            return Vec::new();
        };
        let Ok(public) = catalog::parse(&bytes) else {
            return Vec::new();
        };
        let result = cached
            .map_err(InventoryError::from)
            .and_then(|cache| Self::refreshed(&cache, &public, &BTreeSet::new()));
        match result {
            Ok(refreshed) if refreshed.refused == 0 => Vec::new(),
            Ok(refreshed) => vec![format!(
                "{CACHE_FILE}: {} model records a model list cannot use were left out",
                refreshed.refused
            )],
            Err(reason) => vec![format!("{CACHE_FILE} unused: {reason}")],
        }
    }

    /// Every usable record the cache holds that `public` lacks, for the
    /// providers it describes. Only those records are parsed. The bound counts
    /// all of them and the bundled supplement, so it never depends on which
    /// providers are connected.
    fn refreshed(
        cached: &Cached,
        public: &ProfileCatalog<'_>,
        listing_providers: &BTreeSet<&str>,
    ) -> Result<Refreshed, InventoryError> {
        let mut added = BTreeMap::new();
        let mut refused = 0_usize;
        let mut described = 0_usize;
        // The supplement must not count a usable cache entry twice, even
        // for a disconnected provider. Borrow only its keys for this check.
        let mut admitted = BTreeSet::new();
        for (provider, row) in public.providers.as_object().into_iter().flatten() {
            let Some(existing) = row["models"].as_object() else {
                continue;
            };
            let raw = public.models.get(provider);
            described += existing.len() + raw.map_or(0, BTreeMap::len);
            let (Some(id), Some(models)) = (ProviderId::new(provider), cached.models(provider))
            else {
                continue;
            };
            let retain = listing_providers.contains(provider.as_str());
            let mut usable = serde_json::Map::new();
            for (model, record) in models {
                if existing.contains_key(model) || raw.is_some_and(|rows| rows.contains_key(model))
                {
                    continue;
                }
                match serde_json::from_str(record.get())
                    .ok()
                    .and_then(|record| Self::admits(&id, model, record))
                {
                    Some(record) => {
                        admitted.insert((provider.as_str(), model.as_str()));
                        if retain {
                            usable.insert(model.clone(), record);
                        }
                    }
                    None => refused += 1,
                }
            }
            if !usable.is_empty() {
                added.insert(provider.clone(), usable);
            }
        }
        described += admitted.len();
        described += grapt_connections::catalog::supplement_absent_from(
            &public.providers,
            |provider, id| {
                public
                    .models
                    .get(provider)
                    .is_some_and(|models| models.contains_key(id))
                    || admitted.contains(&(provider, id))
            },
        )?;
        if described > MAX_MODELS {
            return Err(InventoryError::RefreshedBound {
                described,
                bound: MAX_MODELS,
            });
        }
        Ok(Refreshed { added, refused })
    }

    /// `record` back if a listing naming `id` could use it as its metadata.
    fn admits(provider: &ProviderId, id: &str, record: Value) -> Option<Value> {
        let mut models = serde_json::Map::new();
        models.insert(id.to_owned(), record);
        let listing = serde_json::json!({ "data": [{ "id": id }] });
        Self::admit_listing(provider, &models, &listing, &mut Vec::new()).ok()?;
        models.remove(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_usable_absent_records_are_added_and_what_is_left_out_is_noticed(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("grapt-refreshed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir(&root)?;
        let catalog = json!({"p":{"id":"p","models":{
            "kept":{"id":"kept","limit":{"context":9}},
            "good":{"id":"good","limit":{"context":5}},
            "bad":{"id":"bad","limit":{"context":0.5}}}}});
        Cached::fetched(&serde_json::to_vec(&catalog)?, None, 1)?.write(&root)?;
        let provider = ProviderId::new("p").ok_or("provider")?;
        let accounts = [InventoryAccount {
            provider: provider.clone(),
            catalog_provider: provider,
            label: None,
            discovery: "unused".into(),
            metadata: Metadata::Catalog,
            shape: DiscoveryShape::ProviderList,
            sign_in: None,
        }];
        let profile = json!({"p":{"id":"p","models":{"kept":{"id":"kept","limit":{"context":1}}}}});
        let bytes = serde_json::to_vec(&profile)?;
        let catalog = catalog::parse(&bytes)?;
        let added = ModelInventory::refreshed_listings(&root, &catalog, &accounts);
        let models = added.get("p").ok_or("missing refreshed provider")?;
        assert!(!models.contains_key("kept"));
        assert_eq!(models["good"]["limit"]["context"], 5);
        assert!(!models.contains_key("bad"));
        std::fs::write(
            root.join("model-catalog.json"),
            serde_json::to_vec(&profile)?,
        )?;
        let notices = ModelInventory::refreshed_catalog_notices(&root);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("1 model records"));
        std::fs::write(
            root.join(grapt_connections::catalog::refresh::CACHE_FILE),
            b"{}",
        )?;
        assert!(ModelInventory::refreshed_listings(&root, &catalog, &accounts).is_empty());
        let notices = ModelInventory::refreshed_catalog_notices(&root);
        assert!(notices.len() == 1 && notices[0].contains("unused"));
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn a_managed_provider_missing_from_the_profile_counts_toward_refresh_admission(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = crate::tmp_guard::Dir::new("refresh-admission")?;
        let models: serde_json::Map<_, _> = (1..MAX_MODELS)
            .map(|id| (id.to_string(), Value::Null))
            .collect();
        let profile = json!({"p":{"id":"p","models":models}});
        std::fs::write(root.join(catalog::FILE), serde_json::to_vec(&profile)?)?;
        // The managed listing for q fills the last slot. Only p changes.
        let mut cache = json!({"q":{"id":"q","models":{"new":{"id":"new"}}}});
        let exact = Cached::fetched(&serde_json::to_vec(&cache)?, None, 0)?;
        cache["p"] = json!({"id":"p","models":{"extra":{"id":"extra"}}});
        let over = Cached::fetched(&serde_json::to_vec(&cache)?, None, 0)?;
        for (from, to) in [(&exact, &over), (&over, &exact)] {
            assert!(ModelInventory::refresh_bound_changed(
                &root,
                from,
                to,
                ["q"].into_iter()
            )?);
            assert!(!ModelInventory::refresh_bound_changed(
                &root,
                from,
                to,
                std::iter::empty()
            )?);
        }
        Ok(())
    }

    #[test]
    fn disconnected_models_count_once_towards_both_bounds() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut profile = json!({"openai":{"id":"openai","models":{
            "gpt-6.2-sol":{"id":"gpt-6.2-sol"}
        }}});
        let supplement =
            grapt_connections::catalog::supplement_absent_from(&profile, |_, _| false)?;
        let models = profile["openai"]["models"]
            .as_object_mut()
            .ok_or("models")?;
        for n in 1..MAX_MODELS - supplement {
            models.insert(n.to_string(), Value::Null);
        }
        let bytes = serde_json::to_vec(&profile)?;
        let parsed = catalog::parse(&bytes)?;
        let cache = Cached::fetched(
            br#"{"openai":{"id":"openai","models":{
            "gpt-6.2-astra":{"id":"gpt-6.2-astra"},
            "bad":{"id":"bad","limit":{"context":0.5}}
        }}}"#,
            None,
            0,
        )?;
        let refreshed = ModelInventory::refreshed(&cache, &parsed, &BTreeSet::new())?;
        assert_eq!(refreshed.refused, 1);
        assert!(refreshed.added.is_empty());
        let extra = Cached::fetched(
            br#"{"openai":{"id":"openai","models":{"extra":{"id":"extra"}}}}"#,
            None,
            0,
        )?;
        assert!(
            matches!(ModelInventory::refreshed(&extra, &parsed, &BTreeSet::new()),
            Err(InventoryError::RefreshedBound { described, bound: MAX_MODELS }) if described == MAX_MODELS + 1)
        );
        profile["openai"]["models"]["extra"] = Value::Null;
        let bytes = serde_json::to_vec(&profile)?;
        let mut parsed = catalog::parse(&bytes)?;
        grapt_connections::catalog::merge_supplement(&mut parsed.providers)?;
        assert!(matches!(
            catalog::project(parsed, &BTreeSet::new()),
            Err(InventoryError::ExceedsBound {
                what: "model catalog",
                bound: "its model bound"
            })
        ));
        Ok(())
    }
}
