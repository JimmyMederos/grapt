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
pub struct CatalogPrice {
    cost: &'static Value,
    /// The most output tokens one call can bill, when the catalog says.
    output_limit: Option<u64>,
}

impl CatalogPrice {
    /// The rates `model` bills at the service tier its requests carry. A tier
    /// the catalog prices as its own mode uses that mode's rates; priority
    /// without one has no known price, while flex without one is billed at
    /// most the standard rates. `auto` runs at the project's default tier,
    /// which may be priority, so it is billed as priority.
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
        let billed_tier = service_tier.and_then(|tier| match tier {
            "priority" | "auto" => Some("priority"),
            "flex" => Some("flex"),
            _ => None,
        });
        let mode = billed_tier.map(|tier| tier_mode_cost(model, tier));
        let base = match mode {
            Some(Some(cost)) => Some(cost),
            Some(None) if billed_tier == Some("priority") => None,
            Some(None) | None => model.get("cost"),
        }
        .filter(|cost| cost.is_object())
        .ok_or(CatalogPriceError::Missing)?;
        // Require priced input and output even before the first dispatch.
        for key in ["input", "output"] {
            rate(base, key)?.ok_or(CatalogPriceError::Missing)?;
        }
        Ok(Self {
            cost: base,
            output_limit: model["limit"]["output"].as_u64(),
        })
    }

    /// The most one call with at most `input` input tokens can bill: every
    /// input token at the dearest input rate and the model's whole output
    /// limit. `None` when the catalog names no output limit.
    pub fn worst_case(self, input: u64) -> Result<Option<MoneyUsd>, CatalogPriceError> {
        let Some(output) = self.output_limit else {
            return Ok(None);
        };
        let band = price_band(self.cost, Some(input))?;
        let input_rate = ["input", "cache_write"]
            .into_iter()
            .filter_map(|key| rate(band, key).transpose())
            .try_fold(0.0_f64, |dearest, rate| rate.map(|rate| dearest.max(rate)))?;
        let output_rate = rate(band, "output")?.ok_or(CatalogPriceError::Missing)?;
        let input = MoneyUsd::new(input as f64 * input_rate / 1_000_000.0)?;
        let output = MoneyUsd::new(output as f64 * output_rate / 1_000_000.0)?;
        Ok(Some(input.checked_add(output)?))
    }

    pub fn estimate(self, usage: PriceUsage) -> Result<MoneyUsd, CatalogPriceError> {
        let band = price_band(self.cost, Some(usage.inclusive_input))?;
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
        // auto may run at a priority project default, so it bills as priority.
        assert_eq!(at("gpt-5.4-mini", Some("auto"))?, 10.5);
        // o3-mini has no priority mode: its priority (and auto) bill is
        // unknown, and flex is never billed above the standard rates.
        for tier in ["priority", "auto"] {
            assert!(matches!(
                CatalogPrice::bundled("openai", "o3-mini", Some(tier)),
                Err(CatalogPriceError::Missing)
            ));
        }
        assert_eq!(at("o3-mini", Some("flex"))?, at("o3-mini", None)?);
        Ok(())
    }

    #[test]
    fn the_worst_case_bills_the_whole_output_limit_at_the_dearest_input_rate(
    ) -> Result<(), CatalogPriceError> {
        // gpt-5.4-mini: a million input at $0.75 and 128k output at $4.5.
        let price = CatalogPrice::bundled("openai", "gpt-5.4-mini", None)?;
        let ceiling = price
            .worst_case(1_000_000)?
            .ok_or(CatalogPriceError::Missing)?;
        assert!((ceiling.amount() - 1.326).abs() < 1e-9, "{ceiling:?}");
        // gpt-6.3-astra carries standard ($8/$40) and >272k ($16/$60) rates.
        let astra = CatalogPrice::bundled("openai", "gpt-6.3-astra", None)?;
        let at_272k = astra.estimate(PriceUsage {
            inclusive_input: 272_000,
            fresh_input: 272_000,
            cache_read: 0,
            cache_write: 0,
            output: 10_000,
        })?;
        assert!((at_272k.amount() - 2.576).abs() < 1e-9, "{at_272k:?}");
        let over_272k = astra.estimate(PriceUsage {
            inclusive_input: 272_001,
            fresh_input: 272_001,
            cache_read: 0,
            cache_write: 0,
            output: 10_000,
        })?;
        assert!(
            (over_272k.amount() - 4.952016).abs() < 1e-9,
            "{over_272k:?}"
        );
        assert!((astra.estimate(million_each())?.amount() - 76.0).abs() < 1e-9);
        let astra_cap = astra
            .worst_case(100_000)?
            .ok_or(CatalogPriceError::Missing)?;
        assert!((astra_cap.amount() - 6.12).abs() < 1e-9, "{astra_cap:?}");
        for tier in ["priority", "auto"] {
            let fast = CatalogPrice::bundled("openai", "gpt-6.3-astra", Some(tier))?;
            assert!((fast.estimate(million_each())?.amount() - 96.0).abs() < 1e-9);
        }
        Ok(())
    }
}
