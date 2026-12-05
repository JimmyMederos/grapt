//! Records from the profile's refreshed public catalog, admitted under the
//! inventory's own record rules. The cache only adds to what the profile
//! already describes, and never blocks the inventory: an unusable cache, or one
//! that would take the catalog past the inventory's bound, adds nothing. Why it
//! adds less than it holds is reported once per service start through
//! [`ModelInventory::refreshed_catalog_notices`], never per inventory load.
use super::*;
use grapt_connections::catalog::refresh::{Cached, CACHE_FILE};

/// The profile's catalog with the cache's usable records added.
struct Refreshed {
    catalog: Value,
    /// Absent records a model list could not use, left out.
    refused: usize,
}

impl ModelInventory {
    /// Add the refreshed catalog's usable records that `public` lacks, for the
    /// providers only provider-listing accounts use. A ChatGPT account's
    /// catalog provider is left as it is, so its listing reads exactly what
    /// first-run validation reads.
    pub(super) fn merge_refreshed(root: &Path, public: &mut Value, accounts: &[InventoryAccount]) {
        let Ok(Some(refreshed)) = Self::refreshed(root, public) else {
            return;
        };
        let codex: BTreeSet<&ProviderId> = accounts
            .iter()
            .filter(|account| account.shape == DiscoveryShape::Codex)
            .map(|account| &account.catalog_provider)
            .collect();
        for account in accounts {
            let provider = account.catalog_provider.as_str();
            if codex.contains(&account.catalog_provider) {
                continue;
            }
            if let Some(models) = refreshed.catalog[provider].get("models") {
                public[provider]["models"] = models.clone();
            }
        }
    }

    /// Why the profile's refreshed catalog adds less than it holds, for the
    /// service's diagnostics. An absent cache, or a profile catalog its own
    /// load refuses, yields none.
    pub fn refreshed_catalog_notices(root: &Path) -> Vec<String> {
        let Ok(public) = read(root, "model-catalog.json") else {
            return Vec::new();
        };
        match Self::refreshed(root, &public) {
            Ok(None) => Vec::new(),
            Ok(Some(refreshed)) if refreshed.refused == 0 => Vec::new(),
            Ok(Some(refreshed)) => vec![format!(
                "{CACHE_FILE}: {} model records a model list cannot use were left out",
                refreshed.refused
            )],
            Err(reason) => vec![format!("{CACHE_FILE} unused: {reason}")],
        }
    }

    /// `public` with every usable absent record the cache holds for the
    /// providers it describes. The bound counts all of them and the bundled
    /// supplement, so it never depends on which providers are connected.
    fn refreshed(root: &Path, public: &Value) -> Result<Option<Refreshed>, String> {
        let Some(cached) = Cached::read(root)? else {
            return Ok(None);
        };
        let mut catalog = public.clone();
        let mut refused = 0_usize;
        for (provider, row) in catalog.as_object_mut().into_iter().flatten() {
            let (Some(id), Some(models), Some(existing)) = (
                ProviderId::new(provider),
                cached.models(provider),
                row["models"].as_object_mut(),
            ) else {
                continue;
            };
            for (model, record) in models {
                if existing.contains_key(model) {
                    continue;
                }
                if Self::admits(&id, model, record) {
                    existing.insert(model.clone(), record.clone());
                } else {
                    refused += 1;
                }
            }
        }
        let mut counted = catalog.clone();
        grapt_connections::catalog::merge_supplement(&mut counted)?;
        let described: usize = counted.as_object().map_or(0, |providers| {
            providers
                .values()
                .filter_map(|row| row["models"].as_object())
                .map(serde_json::Map::len)
                .sum()
        });
        if described > MAX_MODELS {
            return Err(format!(
                "with it the catalog would describe {described} models, \
                 more than the {MAX_MODELS} a model list holds"
            ));
        }
        Ok(Some(Refreshed { catalog, refused }))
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
        }];
        let profile = json!({"p":{"id":"p","models":{"kept":{"id":"kept","limit":{"context":1}}}}});
        let mut public = profile.clone();
        ModelInventory::merge_refreshed(&root, &mut public, &accounts);
        let models = &public["p"]["models"];
        assert_eq!(models["kept"]["limit"]["context"], 1);
        assert_eq!(models["good"]["limit"]["context"], 5);
        assert!(models["bad"].is_null());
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
        let mut public = profile.clone();
        ModelInventory::merge_refreshed(&root, &mut public, &accounts);
        assert_eq!(public, profile);
        let notices = ModelInventory::refreshed_catalog_notices(&root);
        assert!(notices.len() == 1 && notices[0].contains("unused"));
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }
}
