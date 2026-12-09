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
    pub fn bundled(provider: &str, model: &str) -> Result<Self, CatalogPriceError> {
        let base = snapshot()?
            .get(provider)
            .and_then(|provider| provider.get("models"))
            .and_then(|models| models.get(model))
            .and_then(|model| model.get("cost"))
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
