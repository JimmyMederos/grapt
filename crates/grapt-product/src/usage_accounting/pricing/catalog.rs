//! Imported public catalog rates are USD per million, not observed billing.
use super::{CostTruth, PricePolicy, ReconciledUsage};
use serde_json::{json, Value};

/// Price an exact model's reconciled usage through the existing estimator.
/// Unsupported or ambiguous catalog tiers refuse instead of using a cheaper band.
pub fn catalog_cost(
    provider: &str,
    model: &str,
    metadata: &Value,
    usage: &ReconciledUsage,
) -> Result<(CostTruth, Option<&'static str>), String> {
    let Some(base) = metadata.get("cost").filter(|value| value.is_object()) else {
        return Ok((CostTruth::Unavailable, Some("catalog-price-unavailable")));
    };
    let selected = grapt_connections::catalog::pricing::price_band(
        base,
        usage.input_total().map(|field| field.count().value()),
    )
    .map_err(|error| error.to_string())?;
    let policy = json!({"schema":"secode.price-policy.v1","version":"imported-catalog-usd-per-million",
        "models":[{"provider":provider,"model":model,"output_basis":"includes-reasoning",
            "usd_per_million_fresh_input":selected.get("input"),
            "usd_per_million_cache_read":selected.get("cache_read"),
            "usd_per_million_cache_write":selected.get("cache_write"),
            "usd_per_million_output":selected.get("output")}]});
    PricePolicy::decode(&serde_json::to_vec(&policy).map_err(|error| error.to_string())?)?
        .estimate(provider, model, usage)
}

#[cfg(test)]
mod tests;
