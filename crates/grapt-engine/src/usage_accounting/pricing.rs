//! Explicit fixture/operator prices, never a provider billing claim.
use crate::cache_accounting::CostTruth;
use grapt_types::{MoneyUsd, PolicyVersion, ReconciledUsage};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const MAX_POLICY_BYTES: usize = 65_536;
const MAX_MODELS: usize = 128;
mod pinned;
pub use pinned::{assistant as assistant_cost, pinned, pinned_digest};

/// Why a price policy was refused or an estimate could not be made. An
/// unavailable price is not an error: it is `CostTruth::Unavailable`.
#[derive(Debug, thiserror::Error)]
pub enum PriceError {
    #[error("price policy exceeds 65536 bytes")]
    TooLarge,
    #[error("price policy is not valid closed-schema JSON")]
    NotJson(#[source] serde_json::Error),
    #[error("unsupported price policy schema")]
    Schema,
    #[error("price identity must be 1..128 bytes without control characters")]
    Identity,
    #[error("price policy requires 1..128 model entries")]
    ModelCount,
    #[error("price policy has ambiguous duplicate model rates")]
    DuplicateModel,
    #[error("price rates must be finite nonnegative USD per million tokens")]
    Rate,
    #[error("required usage coordinate disappeared")]
    CoordinateGone,
    #[error("required price rate disappeared")]
    RateGone,
    #[error("estimated cost arithmetic overflow")]
    CostOverflow(#[source] grapt_types::MoneyError),
    #[error("estimated cost arithmetic underflow")]
    CostUnderflow,
    #[error("estimated cost sum overflow")]
    SumOverflow(#[source] grapt_types::MoneyError),
    #[error("invalid price policy version")]
    Version,
    #[error("{0}")]
    CatalogBand(#[source] grapt_connections::catalog::pricing::CatalogPriceError),
    #[error("{0}")]
    CatalogEncode(#[source] serde_json::Error),
    #[error("{0}")]
    Usage(#[source] grapt_types::usage::UsageReconciliationError),
    #[error("{0}")]
    Pinned(#[source] &'static PriceError),
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PricePolicy {
    schema: String,
    version: String,
    models: Vec<ModelPrice>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ModelPrice {
    provider: String,
    model: String,
    /// Output includes reasoning: pricing reasoning separately would double charge.
    output_basis: OutputBasis,
    usd_per_million_fresh_input: Option<f64>,
    usd_per_million_cache_read: Option<f64>,
    usd_per_million_cache_write: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    usd_per_million_cache_write_5m: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    usd_per_million_cache_write_1h: Option<f64>,
    usd_per_million_output: Option<f64>,
    /// Refuse requests outside a pinned price band instead of underpricing them.
    input_token_limit: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum OutputBasis {
    IncludesReasoning,
}

impl PricePolicy {
    pub fn decode(bytes: &[u8]) -> Result<Self, PriceError> {
        if bytes.len() > MAX_POLICY_BYTES {
            return Err(PriceError::TooLarge);
        }
        let policy: Self = serde_json::from_slice(bytes).map_err(PriceError::NotJson)?;
        if policy.schema != "secode.price-policy.v1" {
            return Err(PriceError::Schema);
        }
        identity(&policy.version)?;
        if policy.models.is_empty() || policy.models.len() > MAX_MODELS {
            return Err(PriceError::ModelCount);
        }
        let mut seen = BTreeSet::new();
        for model in &policy.models {
            identity(&model.provider)?;
            identity(&model.model)?;
            if !seen.insert((&model.provider, &model.model)) {
                return Err(PriceError::DuplicateModel);
            }
            for rate in model.all_rates().into_iter().flatten() {
                if !rate.is_finite() || rate.is_sign_negative() {
                    return Err(PriceError::Rate);
                }
            }
        }
        Ok(policy)
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn estimate(
        &self,
        provider: &str,
        model: &str,
        usage: &ReconciledUsage,
    ) -> Result<(CostTruth, Option<&'static str>), PriceError> {
        let Some(price) = self
            .models
            .iter()
            .find(|p| p.provider == provider && p.model == model)
        else {
            return Ok((CostTruth::Unavailable, Some("model-price-unavailable")));
        };
        if price.input_token_limit.is_some_and(|limit| {
            usage
                .input_total()
                .is_none_or(|field| field.count().value() > limit)
        }) {
            return Ok((CostTruth::Unavailable, Some("input-price-band-unavailable")));
        }
        let fields = [
            usage.input_fresh(),
            usage.cache_read(),
            usage.cache_write(),
            usage.output(),
        ];
        if fields.iter().any(|field| field.is_none()) {
            return Ok((
                CostTruth::Unavailable,
                Some("usage-coordinates-unavailable"),
            ));
        }
        if price.rates().iter().any(Option::is_none) {
            return Ok((CostTruth::Unavailable, Some("price-rate-unavailable")));
        }
        let mut total = MoneyUsd::ZERO;
        let mut add_cost = |count: u64, rate: f64| -> Result<(), PriceError> {
            let amount = MoneyUsd::new(count as f64 * rate / 1_000_000.0)
                .map_err(PriceError::CostOverflow)?;
            if amount == MoneyUsd::ZERO && count != 0 && rate != 0.0 {
                return Err(PriceError::CostUnderflow);
            }
            total = total.checked_add(amount).map_err(PriceError::SumOverflow)?;
            Ok(())
        };
        let fresh = usage.input_fresh().ok_or(PriceError::CoordinateGone)?;
        let cache_read = usage.cache_read().ok_or(PriceError::CoordinateGone)?;
        let cache_write = usage.cache_write().ok_or(PriceError::CoordinateGone)?;
        let output = usage.output().ok_or(PriceError::CoordinateGone)?;
        add_cost(
            fresh.count().value(),
            price
                .usd_per_million_fresh_input
                .ok_or(PriceError::RateGone)?,
        )?;
        add_cost(
            cache_read.count().value(),
            price
                .usd_per_million_cache_read
                .ok_or(PriceError::RateGone)?,
        )?;
        if !charge_cache_write(price, usage, cache_write.count().value(), &mut add_cost)? {
            return Ok((
                CostTruth::Unavailable,
                Some("usage-coordinates-unavailable"),
            ));
        }
        add_cost(
            output.count().value(),
            price.usd_per_million_output.ok_or(PriceError::RateGone)?,
        )?;
        let policy = PolicyVersion::new(self.version.clone()).ok_or(PriceError::Version)?;
        Ok((
            CostTruth::Estimated {
                amount: total,
                policy,
            },
            None,
        ))
    }
}

fn charge_cache_write(
    price: &ModelPrice,
    usage: &ReconciledUsage,
    cache_write: u64,
    add_cost: &mut impl FnMut(u64, f64) -> Result<(), PriceError>,
) -> Result<bool, PriceError> {
    let fallback_write_rate = price
        .usd_per_million_cache_write
        .ok_or(PriceError::RateGone)?;
    if usage.cache_write_5m().is_none() && usage.cache_write_1h().is_none() {
        add_cost(cache_write, fallback_write_rate)?;
        return Ok(true);
    }
    let w5 = usage
        .cache_write_5m()
        .map_or(0, |field| field.count().value());
    let w1 = usage
        .cache_write_1h()
        .map_or(0, |field| field.count().value());
    let Some(attributed) = w5.checked_add(w1) else {
        return Ok(false);
    };
    if attributed > cache_write {
        return Ok(false);
    }
    let rate_5m = price
        .usd_per_million_cache_write_5m
        .unwrap_or(fallback_write_rate);
    let rate_1h = price
        .usd_per_million_cache_write_1h
        .unwrap_or(fallback_write_rate);
    add_cost(w5, rate_5m)?;
    add_cost(w1, rate_1h)?;
    let remainder = cache_write - attributed;
    if remainder > 0 {
        add_cost(remainder, fallback_write_rate)?;
    }
    Ok(true)
}

impl ModelPrice {
    fn rates(&self) -> [Option<f64>; 4] {
        [
            self.usd_per_million_fresh_input,
            self.usd_per_million_cache_read,
            self.usd_per_million_cache_write,
            self.usd_per_million_output,
        ]
    }

    fn all_rates(&self) -> [Option<f64>; 6] {
        [
            self.usd_per_million_fresh_input,
            self.usd_per_million_cache_read,
            self.usd_per_million_cache_write,
            self.usd_per_million_cache_write_5m,
            self.usd_per_million_cache_write_1h,
            self.usd_per_million_output,
        ]
    }
}

fn identity(value: &str) -> Result<(), PriceError> {
    if value.is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
        return Err(PriceError::Identity);
    }
    Ok(())
}

/// Price an exact model's reconciled usage through the existing estimator,
/// from imported public catalog rates: USD per million, not observed billing.
/// Unsupported or ambiguous catalog tiers refuse instead of using a cheaper band.
pub fn catalog_cost(
    provider: &str,
    model: &str,
    metadata: &serde_json::Value,
    usage: &ReconciledUsage,
) -> Result<(CostTruth, Option<&'static str>), PriceError> {
    let Some(base) = metadata.get("cost").filter(|value| value.is_object()) else {
        return Ok((CostTruth::Unavailable, Some("catalog-price-unavailable")));
    };
    let selected = grapt_connections::catalog::pricing::price_band(
        base,
        usage.input_total().map(|field| field.count().value()),
    )
    .map_err(PriceError::CatalogBand)?;
    let cache_write_5m = selected.get("cache_write").cloned();
    // Anthropic's documented 1h cache-write rate is 2.0x base input; models.dev
    // carries the 5m (1.25x) rate in `cache_write`. Use an explicit `cache_write_1h`
    // rate if present, otherwise derive 2.0x input for Anthropic/Vertex-Anthropic
    // when a TTL breakdown is priced.
    let cache_write_1h = selected.get("cache_write_1h").cloned().or_else(|| {
        matches!(
            provider,
            "anthropic" | "google-vertex-anthropic" | "vertex-anthropic"
        )
        .then(|| {
            selected
                .get("input")
                .and_then(serde_json::Value::as_f64)
                .filter(|rate| rate.is_finite() && !rate.is_sign_negative())
                .map(|input| serde_json::json!(input * 2.0))
        })
        .flatten()
    });
    let policy = serde_json::json!({"schema":"secode.price-policy.v1","version":"imported-catalog-usd-per-million",
        "models":[{"provider":provider,"model":model,"output_basis":"includes-reasoning",
            "usd_per_million_fresh_input":selected.get("input"),
            "usd_per_million_cache_read":selected.get("cache_read"),
            "usd_per_million_cache_write":selected.get("cache_write"),
            "usd_per_million_cache_write_5m":cache_write_5m,
            "usd_per_million_cache_write_1h":cache_write_1h,
            "usd_per_million_output":selected.get("output")}]});
    PricePolicy::decode(&serde_json::to_vec(&policy).map_err(PriceError::CatalogEncode)?)?
        .estimate(provider, model, usage)
}

/// Final cost coverage is stricter than an estimate over the observed subtotal.
pub fn final_usage(usage: &ReconciledUsage) -> bool {
    [
        usage.input_fresh(),
        usage.cache_read(),
        usage.cache_write(),
        usage.output(),
    ]
    .into_iter()
    .all(|field| {
        field.is_some_and(|field| {
            matches!(
                field.phase(),
                grapt_types::UsageObservationPhase::Terminal
                    | grapt_types::UsageObservationPhase::Reconciled
            )
        })
    })
}

#[cfg(test)]
mod catalog_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_types::{AttemptUsage, TokenCount, UsageField, UsageObservationPhase};
    use serde_json::json;

    fn policy(rate: f64) -> Vec<u8> {
        serde_json::to_vec(&json!({"schema":"secode.price-policy.v1","version":"fixture-v1",
            "models":[{"provider":"fixture","model":"deterministic","output_basis":"includes-reasoning",
                "usd_per_million_fresh_input":rate,"usd_per_million_cache_read":rate/10.0,
                "usd_per_million_cache_write":rate*2.0,"usd_per_million_output":rate*3.0}]}))
            .unwrap_or_else(|e| panic!("fixture encoding: {e}"))
    }

    fn usage(fresh: Option<u64>) -> Result<ReconciledUsage, String> {
        let field = |count| {
            TokenCount::new(count)
                .map(UsageField::reported)
                .map_err(|e| e.to_string())
        };
        let fresh = fresh.map(field).transpose()?.unwrap_or(UsageField::ABSENT);
        let usage = AttemptUsage::observed(
            field(110)?,
            fresh,
            field(10)?,
            field(4)?,
            field(7)?,
            field(3)?,
            field(120)?,
            UsageObservationPhase::Terminal,
        );
        grapt_types::usage::reconcile_usage(&[usage]).map_err(|e| e.to_string())
    }

    #[test]
    fn lua_estimate_prices_disjoint_coordinates_and_never_claims_billing(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let policy = PricePolicy::decode(&policy(1.0))?;
        let (truth, reason) = policy.estimate("fixture", "deterministic", &usage(Some(100))?)?;
        assert_eq!(reason, None);
        match truth {
            CostTruth::Estimated { amount, policy } => {
                assert!(
                    (amount.amount() - 0.0001367).abs() < 1e-15,
                    "estimate charged a usage coordinate twice"
                );
                assert_eq!(policy.as_str(), "fixture-v1");
            }
            _ => panic!("calculated price must remain estimated"),
        }
        Ok(())
    }

    #[test]
    fn lua_missing_usage_and_price_are_unavailable_but_zero_rate_is_real(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let prices = PricePolicy::decode(&policy(0.0))?;
        let (truth, reason) = prices.estimate("fixture", "deterministic", &usage(None)?)?;
        assert_eq!(truth, CostTruth::Unavailable);
        assert_eq!(reason, Some("usage-coordinates-unavailable"));
        assert_eq!(
            prices.estimate("fixture", "absent", &usage(Some(100))?)?.1,
            Some("model-price-unavailable")
        );
        assert!(
            matches!(prices.estimate("fixture","deterministic",&usage(Some(100))?)?.0,
            CostTruth::Estimated {amount,..} if amount==MoneyUsd::ZERO)
        );
        Ok(())
    }

    #[test]
    fn lua_price_input_refuses_negative_duplicate_unbounded_and_overflow(
    ) -> Result<(), Box<dyn std::error::Error>> {
        assert!(PricePolicy::decode(&policy(-1.0)).is_err());
        assert!(PricePolicy::decode(&vec![b' '; MAX_POLICY_BYTES + 1]).is_err());
        let mut value: serde_json::Value =
            serde_json::from_slice(&policy(1.0)).map_err(|e| e.to_string())?;
        let duplicate = value["models"][0].clone();
        value["models"]
            .as_array_mut()
            .ok_or("models")?
            .push(duplicate);
        assert!(
            PricePolicy::decode(&serde_json::to_vec(&value).map_err(|e| e.to_string())?).is_err()
        );
        let mut value: serde_json::Value =
            serde_json::from_slice(&policy(1.0)).map_err(|e| e.to_string())?;
        value["models"][0]["usd_per_million_fresh_input"] = json!(f64::MAX);
        let prices = PricePolicy::decode(&serde_json::to_vec(&value).map_err(|e| e.to_string())?)?;
        assert!(prices
            .estimate("fixture", "deterministic", &usage(Some(100))?)
            .is_err());
        Ok(())
    }

    #[test]
    fn lua_missing_rate_is_not_free_and_repeated_phases_do_not_add_charge(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut value: serde_json::Value =
            serde_json::from_slice(&policy(1.0)).map_err(|e| e.to_string())?;
        value["models"][0]
            .as_object_mut()
            .ok_or("model")?
            .remove("usd_per_million_output");
        let missing = PricePolicy::decode(&serde_json::to_vec(&value).map_err(|e| e.to_string())?)?;
        assert_eq!(
            missing
                .estimate("fixture", "deterministic", &usage(Some(100))?)?
                .1,
            Some("price-rate-unavailable")
        );
        let field = |count| {
            TokenCount::new(count)
                .map(UsageField::reported)
                .map_err(|e| e.to_string())
        };
        let mut observation = AttemptUsage::observed(
            field(0)?,
            field(0)?,
            field(0)?,
            field(0)?,
            field(0)?,
            field(0)?,
            field(0)?,
            UsageObservationPhase::DuringStream,
        );
        let stream = observation.clone();
        observation.phase = UsageObservationPhase::Terminal;
        let reconciled =
            grapt_types::usage::reconcile_usage(&[stream, observation.clone(), observation])
                .map_err(|e| e.to_string())?;
        assert!(
            matches!(PricePolicy::decode(&policy(1.0))?.estimate("fixture","deterministic",&reconciled)?.0,
            CostTruth::Estimated {amount,..} if amount==MoneyUsd::ZERO)
        );
        Ok(())
    }

    #[test]
    fn mixed_ttl_anthropic_cache_writes_price_5m_and_1h_distinctly(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let field = |count| {
            TokenCount::new(count)
                .map(UsageField::reported)
                .map_err(|e| e.to_string())
        };
        let make = |w5: Option<u64>, w1: Option<u64>| -> Result<ReconciledUsage, String> {
            let total_write = if w5.is_none() && w1.is_none() {
                10_000
            } else {
                w5.unwrap_or(0) + w1.unwrap_or(0)
            };
            let obs = AttemptUsage::observed(
                field(2 + total_write)?,
                field(2)?,
                field(2)?,
                UsageField::ABSENT,
                field(0)?,
                field(total_write)?,
                UsageField::ABSENT,
                UsageObservationPhase::Terminal,
            )
            .with_cache_write_breakdown(
                w5.map(field).transpose()?.unwrap_or(UsageField::ABSENT),
                w1.map(field).transpose()?.unwrap_or(UsageField::ABSENT),
            );
            grapt_types::usage::reconcile_usage(&[obs]).map_err(|e| e.to_string())
        };

        let policy = pinned()?;
        let cost = |usage: &ReconciledUsage| -> Result<f64, Box<dyn std::error::Error>> {
            match policy.estimate("anthropic", "claude-opus-5-5", usage)? {
                (CostTruth::Estimated { amount, .. }, None) => Ok(amount.amount()),
                other => Err(format!("unexpected cost truth: {other:?}").into()),
            }
        };
        assert!((cost(&make(Some(10_000), Some(0))?)? - 0.050048).abs() < 1e-12);
        assert!((cost(&make(Some(0), Some(10_000))?)? - 0.080048).abs() < 1e-12);
        assert!((cost(&make(Some(4_000), Some(6_000))?)? - 0.068048).abs() < 1e-12);
        assert!((cost(&make(None, None)?)? - 0.080048).abs() < 1e-12);

        let meta = json!({"id":"claude-opus-5-5","cost":{"input":4,"output":20,"cache_read":0.2,"cache_write":5}});
        let cat = |usage: &ReconciledUsage| -> Result<f64, Box<dyn std::error::Error>> {
            match catalog_cost("anthropic", "claude-opus-5-5", &meta, usage)? {
                (CostTruth::Estimated { amount, .. }, None) => Ok(amount.amount()),
                other => Err(format!("unexpected catalog truth: {other:?}").into()),
            }
        };
        assert!((cat(&make(Some(10_000), Some(0))?)? - 0.050048).abs() < 1e-12);
        assert!((cat(&make(Some(0), Some(10_000))?)? - 0.080048).abs() < 1e-12);
        assert!((cat(&make(Some(4_000), Some(6_000))?)? - 0.068048).abs() < 1e-12);
        let vertex = match catalog_cost(
            "google-vertex-anthropic",
            "claude-opus-5-5",
            &meta,
            &make(Some(4_000), Some(6_000))?,
        )? {
            (CostTruth::Estimated { amount, .. }, None) => amount.amount(),
            other => return Err(format!("unexpected vertex catalog truth: {other:?}").into()),
        };
        assert!((vertex - 0.068048).abs() < 1e-12);
        Ok(())
    }
}
