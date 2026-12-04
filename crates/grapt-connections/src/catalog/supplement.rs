//! Public model records newer than the bundled snapshot, merged beneath it.
//! A record already present, in the snapshot or a profile's own catalog,
//! always wins; only absent models of providers already described are added.
// Public metadata: models.dev, MIT; see licenses/models-dev/.
use serde_json::Value;

const SUPPLEMENT: &[u8] = include_bytes!("models.dev-2026-12-04-supplement.json");

/// Add the supplement's absent models to `catalog`'s existing providers.
pub fn merge_into(catalog: &mut Value) -> Result<(), String> {
    let supplement: Value =
        serde_json::from_slice(SUPPLEMENT).map_err(|_| "model catalog supplement is invalid")?;
    let providers = supplement
        .as_object()
        .ok_or("model catalog supplement is invalid")?;
    for (provider, row) in providers {
        let models = row["models"]
            .as_object()
            .ok_or("model catalog supplement provider has no models")?;
        let Some(existing) = catalog
            .get_mut(provider)
            .and_then(|provider| provider.get_mut("models"))
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        for (id, model) in models {
            if model["id"].as_str() != Some(id.as_str()) {
                return Err("model catalog supplement identity disagrees with its key".into());
            }
            existing.entry(id.clone()).or_insert_with(|| model.clone());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::merge_into;
    use serde_json::json;

    #[test]
    fn absent_models_are_added_and_present_ones_and_providers_are_kept() -> Result<(), String> {
        let mut catalog = json!({
            "openai": {"id":"openai","models":{"gpt-6.2-sol":{"id":"gpt-6.2-sol","limit":{"context":1}}}},
            "google": {"id":"google","models":{}}
        });
        merge_into(&mut catalog)?;
        assert_eq!(
            catalog["openai"]["models"]["gpt-6.2-sol"]["limit"]["context"],
            1
        );
        assert_eq!(
            catalog["openai"]["models"]["gpt-6.2-astra"]["id"],
            "gpt-6.2-astra"
        );
        assert_eq!(
            catalog["google"]["models"]["gemini-4-neon"]["limit"]["context"],
            1_048_576
        );
        assert!(catalog.get("anthropic").is_none());
        Ok(())
    }
}
