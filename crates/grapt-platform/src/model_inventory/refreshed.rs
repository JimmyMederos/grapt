//! Records from the profile's refreshed public catalog, admitted under the
//! inventory's own record rules. The cache only adds to what the profile
//! already describes. It never blocks the inventory: an unusable cache, a
//! record a listing could not use, or a catalog past the inventory's bound
//! adds nothing and is reported once per load.
use super::*;
use grapt_connections::catalog::refresh::{Cached, CACHE_FILE};

impl ModelInventory {
    /// Add the refreshed catalog's usable records that `public` lacks, for the
    /// providers only provider-listing accounts use. A ChatGPT account's
    /// catalog provider is left as it is, so its listing reads exactly what
    /// first-run validation reads.
    pub(super) fn merge_refreshed(root: &Path, public: &mut Value, accounts: &[InventoryAccount]) {
        let cached = match Cached::read(root) {
            Ok(Some(cached)) => cached,
            Ok(None) => return,
            Err(reason) => return eprintln!("model catalog cache unused: {reason}"),
        };
        let codex: BTreeSet<&ProviderId> = accounts
            .iter()
            .filter(|account| account.shape == DiscoveryShape::Codex)
            .map(|account| &account.catalog_provider)
            .collect();
        let providers: BTreeSet<&ProviderId> = accounts
            .iter()
            .map(|account| &account.catalog_provider)
            .filter(|provider| !codex.contains(provider))
            .collect();
        let mut candidate = public.clone();
        let mut skipped = 0_usize;
        for provider in providers {
            let (Some(models), Some(existing)) = (
                cached.models(provider.as_str()),
                candidate[provider.as_str()]["models"].as_object_mut(),
            ) else {
                continue;
            };
            for (id, record) in models {
                if existing.contains_key(id) {
                    continue;
                }
                if Self::admits(provider, id, record) {
                    existing.insert(id.clone(), record.clone());
                } else {
                    skipped += 1;
                }
            }
        }
        if skipped > 0 {
            eprintln!(
                "{CACHE_FILE}: {skipped} model records the model list cannot use were left out"
            );
        }
        // The bundled supplement follows the cache, as composition would add it.
        if let Err(reason) = grapt_connections::catalog::merge_supplement(&mut candidate) {
            return eprintln!("model catalog cache unused: {reason}");
        }
        let described: usize = candidate.as_object().map_or(0, |providers| {
            providers
                .values()
                .filter_map(|row| row["models"].as_object())
                .map(serde_json::Map::len)
                .sum()
        });
        // Never a partial catalog: past the inventory's bound, add nothing.
        if described > MAX_MODELS {
            return eprintln!(
                "{CACHE_FILE} unused: with it the catalog would describe {described} models, \
                 more than the {MAX_MODELS} a model list holds"
            );
        }
        *public = candidate;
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
