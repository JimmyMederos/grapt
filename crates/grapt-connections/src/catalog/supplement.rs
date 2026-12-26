//! Public model records newer than the bundled snapshot, merged beneath it.
//! A record already present, in the snapshot or a profile's own catalog,
//! always wins; only absent models of providers already described are added.
// Public metadata: models.dev, MIT; see licenses/models-dev/.
use serde_json::Value;
use std::sync::Arc;

use super::CatalogError;

const SUPPLEMENT: &[u8] = include_bytes!("models.dev-2026-12-04-supplement.json");

/// Model records keyed by their id.
type Models = serde_json::Map<String, Value>;

/// The supplement's providers, each with its models.
fn records(bytes: &[u8]) -> Result<Vec<(String, Models)>, CatalogError> {
    let Value::Object(providers) = serde_json::from_slice(bytes).map_err(|error| {
        CatalogError::Parse(
            "model catalog supplement is invalid".into(),
            Some(Arc::new(error)),
        )
    })?
    else {
        return Err(CatalogError::Parse(
            "model catalog supplement is invalid".into(),
            None,
        ));
    };
    providers
        .into_iter()
        .map(|(provider, row)| {
            let Value::Object(mut row) = row else {
                return Err(CatalogError::Parse(
                    "model catalog supplement is invalid".to_owned(),
                    None,
                ));
            };
            let Some(Value::Object(models)) = row.remove("models") else {
                return Err(CatalogError::Refused(
                    "model catalog supplement provider has no models".to_owned(),
                ));
            };
            if models
                .iter()
                .any(|(id, model)| model["id"].as_str() != Some(id.as_str()))
            {
                return Err(CatalogError::Refused(
                    "model catalog supplement identity disagrees with its key".to_owned(),
                ));
            }
            Ok((provider, models))
        })
        .collect()
}

/// Validate the entire small supplement as Values before borrowing its
/// original records, using the same last-key-wins rules as the base index.
pub(super) fn indexed() -> Result<super::Snapshot<'static>, CatalogError> {
    records(SUPPLEMENT)?;
    serde_json::from_slice(SUPPLEMENT).map_err(|error| {
        CatalogError::Parse(
            "model catalog supplement is invalid".into(),
            Some(Arc::new(error)),
        )
    })
}

/// The models `catalog` already describes for `provider`, if it describes it.
fn described<'a>(catalog: &'a Value, provider: &str) -> Option<&'a Models> {
    catalog.get(provider)?.get("models")?.as_object()
}

/// Add the supplement's absent models to `catalog`'s existing providers.
pub fn merge_into(catalog: &mut Value) -> Result<(), CatalogError> {
    merge(catalog, SUPPLEMENT)
}

fn merge(catalog: &mut Value, bytes: &[u8]) -> Result<(), CatalogError> {
    for (provider, models) in records(bytes)? {
        let Some(existing) = catalog
            .get_mut(&provider)
            .and_then(|provider| provider.get_mut("models"))
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        for (id, model) in models {
            existing.entry(id).or_insert(model);
        }
    }
    Ok(())
}

/// How many models [`merge_into`] would add to `catalog`, not counting those
/// `held` names as already added to it.
pub fn absent_from(
    catalog: &Value,
    held: impl Fn(&str, &str) -> bool,
) -> Result<usize, CatalogError> {
    let mut count = 0_usize;
    for (provider, models) in records(SUPPLEMENT)? {
        let Some(existing) = described(catalog, &provider) else {
            continue;
        };
        count += models
            .keys()
            .filter(|id| !existing.contains_key(*id) && !held(&provider, id))
            .count();
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::{absent_from, merge, merge_into, CatalogError};
    use serde_json::json;

    #[test]
    fn validate_all_records_before_merging_with_last_id_winning() -> Result<(), CatalogError> {
        let mut target = json!({"a":{"models":{}}});
        let before = target.clone();
        let invalid = br#"{"a":{"models":{"ok":{"id":"ok"}}},"b":{"models":{"m":["m"]}}}"#;
        assert!(matches!(
            merge(&mut target, invalid),
            Err(CatalogError::Refused(_))
        ));
        assert_eq!(target, before);
        let invalid = br#"{"a":{"models":{"a":{"id":"a"},"b":{"id":"b","x":1e400}}}}"#;
        assert!(matches!(
            merge(&mut target, invalid),
            Err(CatalogError::Parse(_, Some(_)))
        ));
        assert_eq!(target, before);
        merge(
            &mut target,
            br#"{"a":{"models":{"m":{"id":"wrong","id":"m"}}}}"#,
        )?;
        assert_eq!(target["a"]["models"]["m"], json!({"id":"m"}));
        Ok(())
    }

    #[test]
    fn absent_models_are_added_and_present_ones_and_providers_are_kept() -> Result<(), CatalogError>
    {
        let mut catalog = json!({
            "openai": {"id":"openai","models":{"gpt-6.2-sol":{"id":"gpt-6.2-sol","limit":{"context":1}}}},
            "google": {"id":"google","models":{}}
        });
        let absent = absent_from(&catalog, |provider, id| {
            provider == "openai" && id == "gpt-6.2-astra"
        })?;
        let models = |catalog: &serde_json::Value| -> usize {
            ["openai", "google"]
                .iter()
                .filter_map(|provider| catalog[*provider]["models"].as_object())
                .map(serde_json::Map::len)
                .sum()
        };
        let before = models(&catalog);
        merge_into(&mut catalog)?;
        assert_eq!(models(&catalog) - before, absent + 1);
        assert_eq!(
            catalog["openai"]["models"]["gpt-6.2-sol"]["limit"]["context"],
            1
        );
        assert_eq!(
            catalog["openai"]["models"]["gpt-6.2-astra"]["id"],
            "gpt-6.2-astra"
        );
        let astra = &catalog["openai"]["models"]["gpt-6.3-astra"];
        assert_eq!(astra["canonical_model_id"], "openai/gpt-6.3-astra");
        assert_eq!(astra["limit"]["context"], 1_050_000);
        assert_eq!(astra["limit"]["input"], 922_000);
        assert_eq!(astra["limit"]["output"], 128_000);
        assert_eq!(astra["release_date"], "2026-12-11");
        assert_eq!(astra["cost"]["input"], 8);
        assert_eq!(astra["cost"]["output"], 40);
        assert_eq!(
            astra["reasoning_options"][0]["values"],
            json!(["low", "medium", "high", "xhigh", "max"])
        );
        assert_eq!(
            catalog["google"]["models"]["gemini-4-neon"]["limit"]["context"],
            1_048_576
        );
        assert!(catalog.get("anthropic").is_none());
        Ok(())
    }
}
