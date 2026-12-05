//! Records from the profile's refreshed public catalog, admitted under the
//! inventory's own record rules. The cache only adds to what the profile
//! already describes: an unusable cache, or a record a listing could not use,
//! adds nothing. The service's refresh reports and replaces an unusable cache.
use super::*;
use grapt_connections::catalog::refresh::Cached;

impl ModelInventory {
    /// Add the refreshed catalog's usable records that `public` lacks, for the
    /// providers that provider-listing accounts connect to.
    pub(super) fn merge_refreshed(root: &Path, public: &mut Value, accounts: &[InventoryAccount]) {
        let Ok(Some(cached)) = Cached::read(root) else {
            return;
        };
        let providers: BTreeSet<&ProviderId> = accounts
            .iter()
            .filter(|account| account.shape != DiscoveryShape::Codex)
            .map(|account| &account.catalog_provider)
            .collect();
        let mut additions = Vec::new();
        for provider in providers {
            let (Some(models), Some(existing)) = (
                cached.models(provider.as_str()),
                public[provider.as_str()]["models"].as_object(),
            ) else {
                continue;
            };
            for (id, record) in models {
                if !existing.contains_key(id) && Self::admits(provider, id, record) {
                    additions.push((provider.as_str(), id, record));
                }
            }
        }
        let described = public.as_object().map_or(0, |providers| {
            providers
                .values()
                .filter_map(|row| row["models"].as_object())
                .map(serde_json::Map::len)
                .sum()
        });
        // Never a partial catalog: past the inventory's bound, add nothing.
        if described + additions.len() > MAX_MODELS {
            return;
        }
        for (provider, id, record) in additions {
            if let Some(models) = public[provider]["models"].as_object_mut() {
                models.insert(id.clone(), record.clone());
            }
        }
    }

    /// Whether a listing naming `id` could use `record` as its metadata.
    fn admits(provider: &ProviderId, id: &str, record: &Value) -> bool {
        let mut models = serde_json::Map::new();
        models.insert(id.to_owned(), record.clone());
        let listing = serde_json::json!({ "data": [{ "id": id }] });
        Self::admit_listing(provider, &models, &listing, &mut Vec::new()).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_usable_absent_records_are_added_and_a_corrupt_cache_adds_nothing(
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
        }];
        let profile = json!({"p":{"id":"p","models":{"kept":{"id":"kept","limit":{"context":1}}}}});
        let mut public = profile.clone();
        ModelInventory::merge_refreshed(&root, &mut public, &accounts);
        let models = &public["p"]["models"];
        assert_eq!(models["kept"]["limit"]["context"], 1);
        assert_eq!(models["good"]["limit"]["context"], 5);
        assert!(models["bad"].is_null());
        std::fs::write(
            root.join(grapt_connections::catalog::refresh::CACHE_FILE),
            b"{}",
        )?;
        let mut public = profile.clone();
        ModelInventory::merge_refreshed(&root, &mut public, &accounts);
        assert_eq!(public, profile);
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }
}
