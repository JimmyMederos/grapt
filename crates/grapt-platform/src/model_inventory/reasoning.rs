//! Offered reasoning controls, read from discovery before model selection.
//! Claude capability shape: https://platform.claude.com/docs/en/api/models/retrieve.
//! Fallback levels follow the documented effort compatibility table.
use super::InventoryError;
use grapt_provider::ClaudeLine;
use grapt_types::ModelVariantId;
use serde_json::Value;

/// The variants a model offers, most authoritative first: the account's own
/// discovery levels, Claude's discovered capability shape, the catalog's
/// declared effort levels, then the documented fallback lists below. Catalog
/// levels are kept only where this provider's wire can send them.
pub(super) fn offered(
    provider: &str,
    id: &str,
    row: &Value,
    catalog: Option<&Value>,
) -> Result<Vec<ModelVariantId>, InventoryError> {
    choices(provider, id, row, catalog).map(|(levels, _)| levels)
}

/// Selectable levels and whether they are unverified request values.
pub(super) fn choices(
    provider: &str,
    id: &str,
    row: &Value,
    catalog: Option<&Value>,
) -> Result<(Vec<ModelVariantId>, bool), InventoryError> {
    let mut passthrough = false;
    let names = if let Some(levels) = row.get("supported_reasoning_levels") {
        discovered_levels(levels)?
    } else if let Some(names) = claude_capabilities(provider, row)? {
        names
    } else if let Some(names) = catalog_levels(provider, id, catalog)? {
        names
    } else if grapt_connections::catalog::endpoint_provider(provider)
        .is_some_and(|endpoint| endpoint.local.is_some())
    {
        passthrough = true;
        vec!["none", "minimal", "low", "medium", "high", "xhigh", "max"]
    } else {
        fallback(provider, id).to_vec()
    };
    // Discovery refuses repeats and catalog levels are deduplicated above, but
    // the Claude, passthrough and fallback lists are hand-written tables: this
    // one check keeps a repeated or malformed table entry from ever reaching a
    // picker as two rows of one level.
    let mut variants = Vec::new();
    for name in names {
        let variant = ModelVariantId::new(name)
            .ok_or(InventoryError::Invalid("reasoning effort identity"))?;
        if variants.contains(&variant) {
            return Err(InventoryError::Repeated("model reasoning level"));
        }
        variants.push(variant);
    }
    Ok((variants, passthrough))
}

fn discovered_levels(levels: &Value) -> Result<Vec<&str>, InventoryError> {
    let levels = levels
        .as_array()
        .ok_or(InventoryError::NotArray("model reasoning levels"))?;
    if levels.len() > super::MAX_VARIANTS {
        return Err(InventoryError::ExceedBound {
            what: "model reasoning levels",
            bound: "their bound",
        });
    }
    let mut seen = Vec::new();
    let mut names = Vec::new();
    for level in levels {
        let name = level
            .get("effort")
            .and_then(Value::as_str)
            .ok_or(InventoryError::HasNo {
                what: "reasoning level",
                missing: "effort",
            })?;
        if seen.contains(&name) {
            return Err(InventoryError::Repeated("model reasoning level"));
        }
        seen.push(name);
        ModelVariantId::new(name).ok_or(InventoryError::Invalid("reasoning effort identity"))?;
        if on_the_wire(name) {
            names.push(name);
        }
    }
    Ok(names)
}

/// Whether a discovered level is a request effort. Discovery also lists
/// modes a client handles itself (`ultra`, `persistent`); a request carrying
/// one is refused, so they are never offered as picker choices.
pub(super) fn on_the_wire(effort: &str) -> bool {
    grapt_provider::ReasoningEffort::parse(effort).is_some()
}

/// Claude's discovered effort capability, when the listing states one.
fn claude_capabilities<'a>(
    provider: &str,
    row: &'a Value,
) -> Result<Option<Vec<&'a str>>, InventoryError> {
    if provider != "anthropic" {
        return Ok(None);
    }
    let Some(effort) = row
        .pointer("/capabilities/effort")
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    let mut names = Vec::new();
    if !effort
        .get("supported")
        .and_then(Value::as_bool)
        .ok_or(InventoryError::InvalidSupport("effort"))?
    {
        return Ok(Some(names));
    }
    for name in ["low", "medium", "high", "xhigh", "max"] {
        if name == "xhigh" && effort.get(name).is_none_or(Value::is_null) {
            continue;
        }
        if effort
            .get(name)
            .and_then(|level| level.get("supported"))
            .and_then(Value::as_bool)
            .ok_or(InventoryError::InvalidSupport("effort level"))?
        {
            names.push(name);
        }
    }
    if names.is_empty() {
        return Err(InventoryError::HasNo {
            what: "effort support",
            missing: "offered levels",
        });
    }
    Ok(Some(names))
}

/// The effort levels the catalog declares for this model, kept in catalog
/// order where this provider's wire can send them. `None` when the catalog
/// declares no effort levels this wire can use.
fn catalog_levels<'a>(
    provider: &str,
    id: &str,
    catalog: Option<&'a Value>,
) -> Result<Option<Vec<&'a str>>, InventoryError> {
    let Some(options) = catalog
        .and_then(|record| record.get("reasoning_options"))
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    let options = options
        .as_array()
        .ok_or(InventoryError::NotArray("catalog reasoning options"))?;
    let mut names = Vec::new();
    for option in options {
        if option.get("type").and_then(Value::as_str) != Some("effort") {
            continue;
        }
        let values =
            option
                .get("values")
                .and_then(Value::as_array)
                .ok_or(InventoryError::HasNo {
                    what: "catalog effort option",
                    missing: "values",
                })?;
        if values.len() > super::MAX_VARIANTS {
            return Err(InventoryError::ExceedBound {
                what: "catalog effort levels",
                bound: "their bound",
            });
        }
        for value in values {
            let name = value
                .as_str()
                .ok_or(InventoryError::NotString("catalog effort level"))?;
            if sendable(provider, id, name) && !names.contains(&name) {
                names.push(name);
            }
        }
    }
    Ok((!names.is_empty()).then_some(names))
}

/// Whether this provider's request can carry `effort` for this model. `none`
/// and `default` are not selectable levels: leaving the variant unset already
/// keeps the provider's default.
fn sendable(provider: &str, id: &str, effort: &str) -> bool {
    match provider {
        "openai" => matches!(
            effort,
            "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
        ),
        "anthropic" => matches!(effort, "low" | "medium" | "high" | "xhigh" | "max"),
        "google" | "google-vertex" if id.starts_with("gemini-") => {
            grapt_provider::gemini_accepts_thinking_level(id, effort)
        }
        _ => false,
    }
}

/// Documented levels for models whose catalog row states none.
fn fallback(provider: &str, id: &str) -> &'static [&'static str] {
    match provider {
        // Apache-2.0, Copyright OpenAI.
        // Only exact API-supported aliases; Ultra is a UI delegation mode,
        // not a wire effort. Unknown models keep their provider defaults.
        "openai" => match id {
            "gpt-6.3-astra"
            | "gpt-6.2-sol"
            | "gpt-6.2-astra"
            | "gpt-6-astra"
            | "gpt-6.1-sol"
            | "gpt-6-sol"
            | "gpt-6-luna"
            | "gpt-5.6-sol"
            | "gpt-5.6-terra"
            | "gpt-5.6-luna"
            | "gpt-daybreak-blue-latest"
            | "gpt-daybreak-red-latest"
            | "codex-auto-review" => &["low", "medium", "high", "xhigh", "max"],
            "gpt-5.5" => &["low", "medium", "high", "xhigh"],
            _ => &[],
        },
        // Later versions keep every level their line already had, so a new
        // release needs no entry. The listing and catalog are read first.
        "anthropic" => match grapt_provider::claude_version(id) {
            Some((_, version)) if version >= (4, 7) => &["low", "medium", "high", "xhigh", "max"],
            Some((_, (4, 6))) => &["low", "medium", "high", "max"],
            Some((ClaudeLine::Opus, (4, 5))) => &["low", "medium", "high"],
            _ => &[],
        },
        // Gemini 4 thinking levels as Google documents them per model.
        "google" | "google-vertex" => match id {
            "gemini-4-neon" | "gemini-4-hydrogen" => &["low", "medium", "high", "xhigh"],
            "gemini-4-argon" | "gemini-4-carbon" => &["low", "medium", "high"],
            _ => &[],
        },
        _ => &[],
    }
}

pub(super) fn default_variant(
    row: &Value,
    variants: &[ModelVariantId],
) -> Result<Option<ModelVariantId>, InventoryError> {
    match row.get("default_reasoning_level") {
        None | Some(Value::Null) => Ok(None),
        // An account default outside its offered list stays unselected.
        // Explicit config/session choices still require catalog admission.
        Some(Value::String(value)) => Ok(variants
            .iter()
            .find(|effort| effort.as_str() == value)
            .cloned()),
        Some(_) => Err(InventoryError::NotString("default reasoning effort")),
    }
}

/// Explicit discovery defaults win; documented native defaults need an offered level.
pub(super) fn default_for(
    provider: &str,
    id: &str,
    row: &Value,
    variants: &[ModelVariantId],
) -> Result<Option<ModelVariantId>, InventoryError> {
    let explicit = default_variant(row, variants)?;
    if provider != "anthropic"
        || row
            .get("default_reasoning_level")
            .is_some_and(|value| !value.is_null())
    {
        return Ok(explicit);
    }
    // A default is not inherited: it has moved between versions of one line.
    // A model missing here is sent no effort, so the provider applies its own.
    let documented = match id {
        "claude-opus-5-6" | "claude-opus-5-5" | "claude-haiku-5-5" => "medium",
        "claude-fable-5-2" | "claude-fable-5-1" | "claude-mythos-5-1" | "claude-fable-5"
        | "claude-mythos-5" | "claude-opus-5" | "claude-sonnet-5-5" | "claude-sonnet-5"
        | "claude-opus-4-8" | "claude-opus-4-7" | "claude-opus-4-6" | "claude-sonnet-4-6"
        | "claude-opus-4-5" => "high",
        _ => return Ok(None),
    };
    Ok(variants
        .iter()
        .find(|variant| variant.as_str() == documented)
        .cloned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn documented_defaults_never_override_discovery_or_invent_unknown_values(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for (id, expected) in [
            ("claude-opus-5-6", Some("medium")),
            ("claude-opus-5-5", Some("medium")),
            ("claude-haiku-5-5", Some("medium")),
            ("claude-opus-4-6", Some("high")),
            ("claude-opus-5-7", None),
            ("unknown", None),
        ] {
            let variants = offered("anthropic", id, &Value::Null, None)?;
            assert_eq!(
                default_for("anthropic", id, &Value::Null, &variants)?
                    .as_ref()
                    .map(ModelVariantId::as_str),
                expected
            );
        }
        let variants = offered("anthropic", "claude-opus-5-5", &Value::Null, None)?;
        assert_eq!(
            default_for(
                "anthropic",
                "claude-opus-5-5",
                &json!({"default_reasoning_level":"low"}),
                &variants
            )?
            .as_ref()
            .map(ModelVariantId::as_str),
            Some("low")
        );
        assert_eq!(
            default_for(
                "anthropic",
                "claude-opus-5-5",
                &json!({"default_reasoning_level":"unsupported"}),
                &variants
            )?,
            None
        );
        assert_eq!(
            default_for("anthropic", "claude-opus-5-5", &Value::Null, &[])?,
            None
        );
        assert!(default_for(
            "anthropic",
            "claude-opus-5-5",
            &json!({"default_reasoning_level":true}),
            &variants
        )
        .is_err());
        Ok(())
    }

    #[test]
    fn effort_capabilities_override_aliases_and_refuse_malformed_levels(
    ) -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(
            offered("anthropic", "claude-opus-5-5", &Value::Null, None)?.len(),
            5
        );
        assert!(offered("anthropic", "unknown", &Value::Null, None)?.is_empty());
        assert_eq!(
            offered("openai", "gpt-6.1-sol", &Value::Null, None)?.len(),
            5
        );
        assert!(offered("openai", "gpt-6.1-sol-custom", &Value::Null, None)?.is_empty());
        assert_eq!(
            offered("openai", "gpt-6.2-sol", &Value::Null, None)?.len(),
            5
        );
        assert_eq!(
            offered("anthropic", "claude-fable-5-2", &Value::Null, None)?.len(),
            5
        );
        assert_eq!(
            offered("google", "gemini-4-neon", &Value::Null, None)?
                .iter()
                .map(ModelVariantId::as_str)
                .collect::<Vec<_>>(),
            ["low", "medium", "high", "xhigh"]
        );
        assert!(offered("google", "gemini-3.5-flash", &Value::Null, None)?.is_empty());
        assert_eq!(
            default_variant(&json!({"default_reasoning_level":"unsupported"}), &[])?,
            None
        );
        assert!(default_variant(&json!({"default_reasoning_level":true}), &[]).is_err());
        assert!(offered(
            "anthropic",
            "claude-opus-5-5",
            &json!({"capabilities":{"effort":{"supported":false}}}),
            None
        )?
        .is_empty());
        let mut row = json!({"capabilities":{"effort":{"supported":true,"low":{"supported":false},"medium":{"supported":false},"high":{"supported":true},"xhigh":{"supported":false},"max":{"supported":false}}}});
        assert_eq!(
            offered("anthropic", "unknown", &row, None)?
                .iter()
                .map(ModelVariantId::as_str)
                .collect::<Vec<_>>(),
            ["high"]
        );
        row["capabilities"]["effort"]["high"]["supported"] = json!("yes");
        assert!(offered("anthropic", "claude-opus-5-5", &row, None).is_err());
        Ok(())
    }
    #[test]
    fn effort_optional_xhigh_is_unoffered_but_malformed_support_refuses(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut row = json!({"capabilities":{"effort":{"supported":true,
            "low":{"supported":true},"medium":{"supported":true},
            "high":{"supported":true},"max":{"supported":false}}}});
        for value in [None, Some(Value::Null)] {
            if let Some(value) = value {
                row["capabilities"]["effort"]["xhigh"] = value;
            }
            assert_eq!(
                offered("anthropic", "unknown", &row, None)?
                    .iter()
                    .map(ModelVariantId::as_str)
                    .collect::<Vec<_>>(),
                ["low", "medium", "high"]
            );
        }
        for value in [
            json!({}),
            json!({"supported":null}),
            json!({"supported":"yes"}),
            json!(false),
        ] {
            row["capabilities"]["effort"]["xhigh"] = value;
            assert!(offered("anthropic", "unknown", &row, None).is_err());
        }
        Ok(())
    }
    #[test]
    fn effort_is_retained_from_the_real_claude_discovery_shape(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let public = json!({"anthropic":{"id":"anthropic","models":{"new-model":{"id":"new-model","limit":{"context":200000}}}}});
        let row = json!({"data":[{"id":"new-model","capabilities":{"effort":{"supported":true,"low":{"supported":false},"medium":{"supported":false},"high":{"supported":true},"xhigh":{"supported":false},"max":{"supported":false}}}}]});
        let inventory = super::super::ModelInventory::first_run(
            public,
            row,
            "anthropic",
            "models.dev-anthropic",
            "anthropic-messages",
        )?;
        let model = inventory.available().first().ok_or("model")?;
        assert_eq!(
            model
                .variants()
                .iter()
                .map(ModelVariantId::as_str)
                .collect::<Vec<_>>(),
            ["high"]
        );
        Ok(())
    }
    #[test]
    fn effort_listing_is_bounded_and_duplicate_values_refuse() {
        for levels in [
            json!(null),
            json!([{"effort":"high"},{"effort":"high"}]),
            json!([{}]),
            json!(vec![json!({"effort":"high"}); 33]),
        ] {
            assert!(offered(
                "openai",
                "any",
                &json!({"supported_reasoning_levels":levels}),
                None
            )
            .is_err());
        }
    }

    #[test]
    fn catalog_levels_offer_what_the_wire_sends_and_yield_to_discovery(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let names = |provider,
                     id,
                     row: &Value,
                     catalog: &Value|
         -> Result<Vec<String>, Box<dyn std::error::Error>> {
            Ok(offered(provider, id, row, Some(catalog))?
                .iter()
                .map(|variant| variant.as_str().to_owned())
                .collect())
        };
        let effort =
            |values: &[&str]| json!({"reasoning_options":[{"type":"effort","values":values}]});
        let declared = effort(&["minimal", "low", "high", "xhigh", "max", "default"]);
        assert_eq!(
            names("google", "gemini-5-future", &Value::Null, &declared)?,
            ["minimal", "low", "high", "xhigh"]
        );
        assert_eq!(
            names(
                "openai",
                "o9",
                &Value::Null,
                &effort(&["none", "low", "high"])
            )?,
            ["low", "high"]
        );
        assert_eq!(
            names("anthropic", "claude-future", &Value::Null, &declared)?,
            ["low", "high", "xhigh", "max"]
        );
        let discovered = json!({"supported_reasoning_levels":[{"effort":"medium"}]});
        assert_eq!(names("openai", "o9", &discovered, &declared)?, ["medium"]);
        // Client-only modes in a listing are never offered, even when they
        // are all the listing states; the catalog does not fill the gap.
        let modes = |levels: &[&str]| {
            let levels: Vec<Value> = levels.iter().map(|e| json!({"effort": e})).collect();
            json!({"supported_reasoning_levels": levels})
        };
        let listed = modes(&["ultra", "medium", "persistent"]);
        assert_eq!(names("openai", "o9", &listed, &declared)?, ["medium"]);
        let client_only = modes(&["ultra", "persistent"]);
        assert!(names("openai", "o9", &client_only, &declared)?.is_empty());
        assert!(names("groq", "any", &Value::Null, &declared)?.is_empty());
        let budget = json!({"reasoning_options":[{"type":"budget_tokens"}]});
        assert_eq!(names("openai", "gpt-5.5", &Value::Null, &budget)?.len(), 4);
        assert!(offered(
            "openai",
            "o9",
            &Value::Null,
            Some(&json!({"reasoning_options":"effort"}))
        )
        .is_err());
        Ok(())
    }
}
