//! Pricing from a catalog's exact provider and model coordinates.

use super::{refresh::Cached, snapshot, CatalogError};
use grapt_types::{MoneyError, MoneyUsd};
use serde_json::Value;
use std::sync::Arc;

mod cache_refresh;
pub use cache_refresh::{
    anthropic_fallback_cache_refresh, supports_unpriced_cache_refresh, CacheRefresh,
    CacheRefreshPlan, CachedPrompt,
};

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
    pub inclusive_input: Option<u64>,
    pub fresh_input: u64,
    pub cache_read: u64,
    /// Written for the provider's default lifetime, or for one it did not say.
    pub cache_write: u64,
    /// Written for one hour, at that lifetime's own rate.
    pub cache_write_1h: u64,
    pub output: u64,
}

#[derive(Debug, Clone)]
enum CostTable {
    Bundled(&'static Value),
    Owned(Arc<Value>),
}

impl CostTable {
    fn as_value(&self) -> &Value {
        match self {
            Self::Bundled(value) => value,
            Self::Owned(value) => value.as_ref(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CatalogPrice {
    cost: CostTable,
    /// The most output tokens one call can bill, when the catalog says.
    output_limit: Option<u64>,
    /// Whether an hour's cache write bills by [`bills_anthropic_hours`].
    anthropic_hours: bool,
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
        let (base, output_limit, anthropic_hours) = select_cost(provider, model, service_tier)?;
        Ok(Self {
            cost: CostTable::Bundled(base),
            output_limit,
            anthropic_hours,
        })
    }

    /// Price `provider`'s model from a single parsed catalog record, applying
    /// the same service-tier, rate, output-limit and Anthropic-hour rules as
    /// [`Self::bundled`].
    pub fn from_model_record(
        provider: &str,
        model: &Value,
        service_tier: Option<&str>,
    ) -> Result<Self, CatalogPriceError> {
        let (base, output_limit, anthropic_hours) = select_cost(provider, model, service_tier)?;
        Ok(Self {
            cost: CostTable::Owned(Arc::new(base.clone())),
            output_limit,
            anthropic_hours,
        })
    }

    /// Look up `provider`/`model` in [`Self::bundled`] first so an external
    /// cache record can never shadow bundled context tiers or rates, and fall
    /// back to the refreshed profile catalog (`cached`) only when bundled
    /// returns [`CatalogPriceError::Missing`]. A malformed record in `cached`
    /// propagates [`CatalogPriceError::Invalid`].
    pub fn lookup(
        cached: Option<&Cached>,
        provider: &str,
        model: &str,
        service_tier: Option<&str>,
    ) -> Result<Self, CatalogPriceError> {
        match Self::bundled(provider, model, service_tier) {
            Ok(price) => return Ok(price),
            Err(CatalogPriceError::Missing) => {}
            Err(error) => return Err(error),
        }
        let Some(raw) = cached
            .and_then(|catalog| catalog.models(provider))
            .and_then(|models| models.get(model))
        else {
            return Err(CatalogPriceError::Missing);
        };
        let record: Value =
            serde_json::from_str(raw.get()).map_err(|_| CatalogPriceError::Invalid)?;
        Self::from_model_record(provider, &record, service_tier)
    }

    /// The most one call with at most `input` input tokens can bill: every
    /// input token at the dearest input rate and the model's whole output
    /// limit. `None` when the catalog names no output limit.
    pub fn worst_case(&self, input: u64) -> Result<Option<MoneyUsd>, CatalogPriceError> {
        self.output_limit
            .map(|output| self.costliest(input, output))
            .transpose()
    }

    /// `input` tokens at the dearest input rate, and `output` tokens.
    fn costliest(&self, input: u64, output: u64) -> Result<MoneyUsd, CatalogPriceError> {
        let band = price_band(self.cost.as_value(), Some(input))?;
        let input_rate = [
            rate(band, "input"),
            rate(band, "cache_write"),
            hour_write_rate(band, self.anthropic_hours),
        ]
        .into_iter()
        .filter_map(Result::transpose)
        .try_fold(0.0_f64, |dearest, rate| rate.map(|rate| dearest.max(rate)))?;
        let output_rate = rate(band, "output")?.ok_or(CatalogPriceError::Missing)?;
        let input = MoneyUsd::new(input as f64 * input_rate / 1_000_000.0)?;
        let output = MoneyUsd::new(output as f64 * output_rate / 1_000_000.0)?;
        Ok(input.checked_add(output)?)
    }

    pub fn estimate(&self, usage: PriceUsage) -> Result<MoneyUsd, CatalogPriceError> {
        let band = price_band(self.cost.as_value(), usage.inclusive_input)?;
        let mut total = MoneyUsd::ZERO;
        for (rate, count) in [
            (rate(band, "input"), usage.fresh_input),
            (rate(band, "cache_read"), usage.cache_read),
            (rate(band, "cache_write"), usage.cache_write),
            (
                hour_write_rate(band, self.anthropic_hours),
                usage.cache_write_1h,
            ),
            (rate(band, "output"), usage.output),
        ] {
            if count != 0 {
                let rate = rate?.ok_or(CatalogPriceError::Missing)?;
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

fn select_cost<'a>(
    provider: &str,
    model: &'a Value,
    service_tier: Option<&str>,
) -> Result<(&'a Value, Option<u64>, bool), CatalogPriceError> {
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
    // Require priced input and output and validate optional rates and context
    // tiers up front so malformed external records fail closed immediately.
    validate_band(base, CatalogPriceError::Missing)?;
    let _ = price_band(base, Some(0))?;
    if let Some(tiers) = base.get("tiers").and_then(Value::as_array) {
        for tier in tiers {
            validate_band(tier, CatalogPriceError::Invalid)?;
        }
    }
    Ok((
        base,
        model["limit"]["output"].as_u64(),
        bills_anthropic_hours(provider),
    ))
}

fn validate_band(
    band: &Value,
    missing_required: CatalogPriceError,
) -> Result<(), CatalogPriceError> {
    for key in ["input", "output"] {
        if rate(band, key)?.is_none() {
            return Err(missing_required);
        }
    }
    for key in ["cache_read", "cache_write", "cache_write_1h"] {
        let _ = rate(band, key)?;
    }
    Ok(())
}

/// What `provider` bills for a million tokens cached for one hour, in `band`.
pub fn cache_write_1h_rate(provider: &str, band: &Value) -> Result<Option<f64>, CatalogPriceError> {
    hour_write_rate(band, bills_anthropic_hours(provider))
}

/// Anthropic documents its one-hour cache write at twice the input rate. The
/// catalog's `cache_write` is its five-minute rate, 1.25 times input.
fn bills_anthropic_hours(provider: &str) -> bool {
    matches!(
        provider,
        "anthropic" | "google-vertex-anthropic" | "vertex-anthropic"
    )
}

/// The rate the catalog names, else Anthropic's documented one, else the rate
/// of any other cache write.
fn hour_write_rate(band: &Value, anthropic_hours: bool) -> Result<Option<f64>, CatalogPriceError> {
    if let Some(named) = rate(band, "cache_write_1h")? {
        return Ok(Some(named));
    }
    if anthropic_hours {
        return Ok(rate(band, "input")?.map(|input| input * 2.0));
    }
    rate(band, "cache_write")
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
            inclusive_input: Some(1_000_000),
            fresh_input: 1_000_000,
            cache_read: 0,
            cache_write: 0,
            cache_write_1h: 0,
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
            inclusive_input: Some(272_000),
            fresh_input: 272_000,
            cache_read: 0,
            cache_write: 0,
            cache_write_1h: 0,
            output: 10_000,
        })?;
        assert!((at_272k.amount() - 2.576).abs() < 1e-9, "{at_272k:?}");
        let over_272k = astra.estimate(PriceUsage {
            inclusive_input: Some(272_001),
            fresh_input: 272_001,
            cache_read: 0,
            cache_write: 0,
            cache_write_1h: 0,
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

    /// An hour's write bills at twice the input rate on Anthropic's own routes,
    /// at the band the request falls in, and elsewhere as any other write.
    #[test]
    fn an_hour_long_cache_write_bills_at_its_own_rate() -> Result<(), CatalogPriceError> {
        let wrote = |provider, model, cache_write, cache_write_1h| {
            let usage = PriceUsage {
                inclusive_input: Some(cache_write + cache_write_1h),
                fresh_input: 0,
                cache_read: 0,
                cache_write,
                cache_write_1h,
                output: 0,
            };
            let cost = CatalogPrice::bundled(provider, model, None)?.estimate(usage)?;
            Ok::<_, CatalogPriceError>(cost.amount())
        };
        for (provider, model, five_minutes, hour, expected) in [
            // claude-opus-5-5: $4 input, $5 for five minutes, so $8 for an hour.
            ("anthropic", "claude-opus-5-5", 10_000, 0, 0.05),
            ("anthropic", "claude-opus-5-5", 0, 10_000, 0.08),
            ("anthropic", "claude-opus-5-5", 4_000, 6_000, 0.068),
            (
                "google-vertex-anthropic",
                "claude-opus-5-5@default",
                4_000,
                6_000,
                0.068,
            ),
            (
                "amazon-bedrock",
                "anthropic.claude-opus-5-5",
                4_000,
                6_000,
                0.05,
            ),
            // claude-haiku-5-5: $0.1 input, and $0.5 above 100k tokens.
            ("anthropic", "claude-haiku-5-5", 0, 100_000, 0.02),
            ("anthropic", "claude-haiku-5-5", 0, 200_000, 0.2),
        ] {
            let cost = wrote(provider, model, five_minutes, hour)?;
            assert!(
                (cost - expected).abs() < 1e-9,
                "{provider}/{model} {five_minutes}+{hour}: {cost}"
            );
        }
        // Every input token may be an hour's write: $8, and 128k output at $20.
        let ceiling = CatalogPrice::bundled("anthropic", "claude-opus-5-5", None)?
            .worst_case(1_000_000)?
            .ok_or(CatalogPriceError::Missing)?;
        assert!((ceiling.amount() - 10.56).abs() < 1e-9, "{ceiling:?}");
        let named = serde_json::json!({"input": 4, "cache_write": 5, "cache_write_1h": 7});
        assert_eq!(cache_write_1h_rate("anthropic", &named)?, Some(7.0));
        Ok(())
    }

    #[test]
    fn lookup_uses_refreshed_cache_and_falls_back_to_bundled(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let body = serde_json::json!({
            "anthropic": {
                "id": "anthropic",
                "models": {
                    "claude-unlisted-cached": {
                        "id": "claude-unlisted-cached",
                        "limit": {"context": 200_000, "output": 16_384},
                        "cost": {"input": 3.0, "output": 15.0, "cache_read": 0.3, "cache_write": 3.75}
                    },
                    "claude-sonnet-4-6": {
                        "id": "claude-sonnet-4-6",
                        "limit": {"context": 200_000, "output": 16_384}
                    }
                }
            }
        });
        let cached = Cached::fetched(&serde_json::to_vec(&body)?, None, 1)?;
        // Absent from bundled, priced from refreshed cache.
        assert!(matches!(
            CatalogPrice::bundled("anthropic", "claude-unlisted-cached", None),
            Err(CatalogPriceError::Missing)
        ));
        let cached_price =
            CatalogPrice::lookup(Some(&cached), "anthropic", "claude-unlisted-cached", None)?;
        assert!((cached_price.estimate(million_each())?.amount() - 18.0).abs() < 1e-9);
        let write_1h = PriceUsage {
            inclusive_input: Some(10_000),
            fresh_input: 0,
            cache_read: 0,
            cache_write: 0,
            cache_write_1h: 10_000,
            output: 0,
        };
        assert!((cached_price.estimate(write_1h)?.amount() - 0.06).abs() < 1e-9);
        // Unpriced entry in cache falls back cleanly to bundled.
        let fallback = CatalogPrice::lookup(Some(&cached), "anthropic", "claude-sonnet-4-6", None)?;
        assert!((fallback.estimate(million_each())?.amount() - 18.0).abs() < 1e-9);
        // Absent from cache falls back cleanly to bundled.
        let bundled = CatalogPrice::lookup(Some(&cached), "openai", "gpt-5.4-mini", None)?;
        assert!((bundled.estimate(million_each())?.amount() - 5.25).abs() < 1e-9);
        // Absent from both remains Missing.
        assert!(matches!(
            CatalogPrice::lookup(Some(&cached), "anthropic", "no-such-model", None),
            Err(CatalogPriceError::Missing)
        ));
        Ok(())
    }

    #[test]
    fn bundled_takes_precedence_and_malformed_cached_records_fail_closed(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let body = serde_json::json!({
            "openai": {
                "id": "openai",
                "models": {
                    // Flat cached record must never shadow bundled context tiers ($76 >272k).
                    "gpt-6.3-astra": {
                        "id": "gpt-6.3-astra",
                        "cost": {"input": 1.0, "output": 2.0}
                    },
                    // Priority mode supplied only in cache for bundled model lacking priority.
                    "o3-mini": {
                        "id": "o3-mini",
                        "cost": {"input": 0.1, "output": 0.2},
                        "experimental": {"modes": {"fast": {
                            "provider": {"body": {"service_tier": "priority"}},
                            "cost": {"input": 5.0, "output": 20.0}
                        }}}
                    }
                }
            },
            "anthropic": {
                "id": "anthropic",
                "models": {
                    "claude-bad-opt": {
                        "id": "claude-bad-opt",
                        "cost": {"input": 3.0, "output": 15.0, "cache_read": -0.3}
                    },
                    "claude-bad-tiers": {
                        "id": "claude-bad-tiers",
                        "cost": {"input": 3.0, "output": 15.0, "tiers": [{"tier": {"size": 0, "type": "context"}, "input": 6.0, "output": 30.0}]}
                    },
                    "claude-tier-no-output": {
                        "id": "claude-tier-no-output",
                        "cost": {"input": 3.0, "output": 15.0, "tiers": [{"tier": {"size": 100000, "type": "context"}, "input": 6.0}]}
                    }
                }
            }
        });
        let cached = Cached::fetched(&serde_json::to_vec(&body)?, None, 1)?;
        // Bundled tiers win over flat external cache record.
        let astra = CatalogPrice::lookup(Some(&cached), "openai", "gpt-6.3-astra", None)?;
        assert!((astra.estimate(million_each())?.amount() - 76.0).abs() < 1e-9);
        // Priority tier falls back to cached mode when bundled lacks priority, and fails closed without it.
        for tier in ["priority", "auto"] {
            let from_cache = CatalogPrice::lookup(Some(&cached), "openai", "o3-mini", Some(tier))?;
            assert!((from_cache.estimate(million_each())?.amount() - 25.0).abs() < 1e-9);
            assert!(matches!(
                CatalogPrice::lookup(None, "openai", "o3-mini", Some(tier)),
                Err(CatalogPriceError::Missing)
            ));
        }
        // Negative optional rates and malformed tiers in cached-only records propagate Invalid.
        for bad in [
            "claude-bad-opt",
            "claude-bad-tiers",
            "claude-tier-no-output",
        ] {
            assert!(
                matches!(
                    CatalogPrice::lookup(Some(&cached), "anthropic", bad, None),
                    Err(CatalogPriceError::Invalid)
                ),
                "{bad}"
            );
        }
        Ok(())
    }
}
