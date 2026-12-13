//! Pricing from the bundled catalog's exact provider and model coordinates.

use super::{snapshot, CatalogError};
use grapt_types::{MoneyError, MoneyUsd};
use serde_json::Value;

#[derive(Debug, thiserror::Error)]
pub enum CatalogPriceError {
    #[error("could not load the model price catalog")]
    Catalog(#[from] CatalogError),
    #[error("no price is available for the selected model")]
    Missing,
    #[error("catalog price is malformed or has unsupported context tiers")]
    Invalid,
    #[error("catalog pricing arithmetic failed: {0}")]
    Arithmetic(#[from] MoneyError),
}

/// Disjoint token coordinates. Output includes any reasoning already included
/// by the provider, so reasoning does not get charged twice.
#[derive(Debug, Clone, Copy)]
pub struct PriceUsage {
    pub inclusive_input: u64,
    pub fresh_input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct CatalogPrice(&'static Value);

impl CatalogPrice {
    /// The rates `model` bills at the service tier its requests carry. A tier
    /// the catalog prices as its own mode uses that mode's rates; priority
    /// without one has no known price, while flex without one is billed at
    /// most the standard rates.
    pub fn bundled(
        provider: &str,
        model: &str,
        service_tier: Option<&str>,
    ) -> Result<Self, CatalogPriceError> {
        let model = snapshot()?
            .get(provider)
            .and_then(|provider| provider.get("models"))
            .and_then(|models| models.get(model))
            .ok_or(CatalogPriceError::Missing)?;
        let mode = service_tier
            .filter(|tier| matches!(*tier, "priority" | "flex"))
            .map(|tier| tier_mode_cost(model, tier));
        let base = match mode {
            Some(Some(cost)) => Some(cost),
            Some(None) if service_tier == Some("priority") => None,
            Some(None) | None => model.get("cost"),
        }
        .filter(|cost| cost.is_object())
        .ok_or(CatalogPriceError::Missing)?;
        // Require priced input and output even before the first dispatch.
        for key in ["input", "output"] {
            rate(base, key)?.ok_or(CatalogPriceError::Missing)?;
        }
        Ok(Self(base))
    }

    pub fn estimate(self, usage: PriceUsage) -> Result<MoneyUsd, CatalogPriceError> {
        let band = price_band(self.0, Some(usage.inclusive_input))?;
        let mut total = MoneyUsd::ZERO;
        for (key, count) in [
            ("input", usage.fresh_input),
            ("cache_read", usage.cache_read),
            ("cache_write", usage.cache_write),
            ("output", usage.output),
        ] {
            if count != 0 {
                let rate = rate(band, key)?.ok_or(CatalogPriceError::Missing)?;
                let cost = MoneyUsd::new(count as f64 * rate / 1_000_000.0)?;
                if cost == MoneyUsd::ZERO && rate > 0.0 {
                    return Err(CatalogPriceError::Invalid);
                }
                total = total.checked_add(cost)?;
            }
        }
        Ok(total)
    }
}

fn rate(band: &Value, key: &str) -> Result<Option<f64>, CatalogPriceError> {
    match band.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .filter(|rate| rate.is_finite() && !rate.is_sign_negative())
            .map(Some)
            .ok_or(CatalogPriceError::Invalid),
    }
}

/// Resolve a rate band without guessing when inclusive input is unavailable.
/// The cost of the catalog mode whose requests name `tier`.
fn tier_mode_cost<'a>(model: &'a Value, tier: &str) -> Option<&'a Value> {
    model
        .get("experimental")?
        .get("modes")?
        .as_object()?
        .values()
        .find(|mode| mode["provider"]["body"]["service_tier"] == tier)?
        .get("cost")
}

pub fn price_band(base: &Value, input: Option<u64>) -> Result<&Value, CatalogPriceError> {
    let Some(tiers) = base.get("tiers") else {
        return Ok(base);
    };
    let input = input.ok_or(CatalogPriceError::Missing)?;
    let tiers = tiers
        .as_array()
        .filter(|tiers| tiers.len() <= 32)
        .ok_or(CatalogPriceError::Invalid)?;
    let mut selected = base;
    let mut threshold = 0;
    let mut seen = std::collections::BTreeSet::new();
    for tier in tiers {
        let band = &tier["tier"];
        let size = band["size"]
            .as_u64()
            .filter(|size| *size > 0)
            .ok_or(CatalogPriceError::Invalid)?;
        if band["type"] != "context" || !seen.insert(size) {
            return Err(CatalogPriceError::Invalid);
        }
        if input > size && size > threshold {
            selected = tier;
            threshold = size;
        }
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn million_each() -> PriceUsage {
        PriceUsage {
            inclusive_input: 1_000_000,
            fresh_input: 1_000_000,
            cache_read: 0,
            cache_write: 0,
            output: 1_000_000,
        }
    }

    #[test]
    fn a_priority_request_bills_at_its_catalog_mode_or_has_no_price(
    ) -> Result<(), CatalogPriceError> {
        let at = |model, tier| -> Result<f64, CatalogPriceError> {
            Ok(CatalogPrice::bundled("openai", model, tier)?
                .estimate(million_each())?
                .amount())
        };
        // gpt-5.4-mini: 0.75 + 4.5 standard, 1.5 + 9 in its priority mode.
        assert_eq!(at("gpt-5.4-mini", None)?, 5.25);
        assert_eq!(at("gpt-5.4-mini", Some("default"))?, 5.25);
        assert_eq!(at("gpt-5.4-mini", Some("priority"))?, 10.5);
        // o3-mini has no priority mode: its priority bill is unknown, and
        // flex is never billed above the standard rates.
        assert!(matches!(
            CatalogPrice::bundled("openai", "o3-mini", Some("priority")),
            Err(CatalogPriceError::Missing)
        ));
        assert_eq!(at("o3-mini", Some("flex"))?, at("o3-mini", None)?);
        Ok(())
    }
}
