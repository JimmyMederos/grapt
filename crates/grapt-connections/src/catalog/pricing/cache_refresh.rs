//! When reading a cached prompt again costs less than letting it expire.
//!
//! A read restarts a cache entry's lifetime at the read rate. Once it expires,
//! the next request writes it again at the write rate. A call made only to read
//! it therefore pays while everything such calls bill stays under the
//! difference, at the model's own catalog rates.

use super::{
    bills_anthropic_hours, hour_write_rate, price_band, rate, CatalogPrice, CatalogPriceError,
    PriceUsage,
};
use grapt_types::{MoneyUsd, PromptCacheTtl};

/// The prompt one call left cached, in the tokens its provider counted.
#[derive(Debug, Clone, Copy)]
pub struct CachedPrompt {
    /// Every input token of the call.
    pub input: u64,
    /// Those it read from the cache or wrote to it.
    pub cached: u64,
    /// The cached tokens that expire with the conversation. The rest, tools and
    /// system instructions, may be cached for longer.
    pub expiring: u64,
}

/// What one more read of a cached prompt bills, and what its expiry would.
#[derive(Debug, Clone, Copy)]
pub struct CacheRefresh {
    call: MoneyUsd,
    saving: MoneyUsd,
    ceiling: MoneyUsd,
}

impl CacheRefresh {
    /// Whether another read still costs less than one expiry after reads that
    /// billed `spent`.
    pub fn pays_after(self, spent: MoneyUsd) -> bool {
        spent
            .checked_add(self.call)
            .is_ok_and(|total| total.amount() < self.saving.amount())
    }

    /// The most one read can bill: a prompt found expired is written again.
    pub fn ceiling(self) -> MoneyUsd {
        self.ceiling
    }
}

/// Outcome of evaluating one refresh read against a catalog price.
#[derive(Debug, Clone, Copy)]
pub enum CacheRefreshPlan {
    /// Reading pays before expiry; carries the call/saving/ceiling math.
    Pays(CacheRefresh),
    /// The catalog price lacks `cache_read` or cache-write rates for `ttl`.
    MissingCacheRates,
    /// Cache rates are present, but even the first read would not save money.
    DoesNotPay,
}

impl CatalogPrice {
    /// Price reading `prompt` again with one output token against writing it
    /// again for `ttl`, distinguishing missing cache rates from non-paying reads.
    pub fn cache_refresh_plan(
        &self,
        prompt: CachedPrompt,
        ttl: PromptCacheTtl,
    ) -> Result<CacheRefreshPlan, CatalogPriceError> {
        let band = price_band(self.cost.as_value(), Some(prompt.input))?;
        let write = match ttl {
            PromptCacheTtl::FiveMinutes => rate(band, "cache_write")?,
            PromptCacheTtl::OneHour => hour_write_rate(band, self.anthropic_hours)?,
        };
        let (Some(read), Some(write)) = (rate(band, "cache_read")?, write) else {
            return Ok(CacheRefreshPlan::MissingCacheRates);
        };
        if read == 0.0 || write <= read {
            return Ok(CacheRefreshPlan::DoesNotPay);
        }
        let cached = prompt.cached.min(prompt.input);
        let expiring = prompt.expiring.min(cached);
        let usage = PriceUsage {
            inclusive_input: Some(prompt.input),
            fresh_input: prompt.input.saturating_sub(cached),
            cache_read: cached,
            cache_write: 0,
            cache_write_1h: 0,
            output: 1,
        };
        let refresh = CacheRefresh {
            call: self.estimate(usage)?,
            saving: MoneyUsd::new(expiring as f64 * (write - read) / 1_000_000.0)?,
            ceiling: self.costliest(prompt.input, 1)?,
        };
        Ok(if refresh.pays_after(MoneyUsd::ZERO) {
            CacheRefreshPlan::Pays(refresh)
        } else {
            CacheRefreshPlan::DoesNotPay
        })
    }

    /// Price reading `prompt` again with one output token against writing it
    /// again for `ttl`. `None` when the catalog names no read or write rate, or
    /// when even the first read would not pay.
    pub fn cache_refresh(
        &self,
        prompt: CachedPrompt,
        ttl: PromptCacheTtl,
    ) -> Result<Option<CacheRefresh>, CatalogPriceError> {
        Ok(match self.cache_refresh_plan(prompt, ttl)? {
            CacheRefreshPlan::Pays(refresh) => Some(refresh),
            CacheRefreshPlan::MissingCacheRates | CacheRefreshPlan::DoesNotPay => None,
        })
    }
}

/// Whether `provider` follows Anthropic's documented prompt-cache multiplier
/// ratios when a model has no catalog price yet.
pub fn supports_unpriced_cache_refresh(provider: &str) -> bool {
    bills_anthropic_hours(provider)
}

/// Cautious dimensionless payoff check for an unpriced Anthropic-family model
/// using Anthropic's documented relative multipliers (1.0 fresh input, 0.1
/// cache read, 1.25 five-minute write, 2.0 one-hour write, 5.0 for 1 output
/// token). Never invents USD amounts or per-model rates.
pub fn anthropic_fallback_cache_refresh(
    provider: &str,
    prompt: CachedPrompt,
    ttl: PromptCacheTtl,
    reads_done: usize,
    max_reads: usize,
) -> bool {
    if !supports_unpriced_cache_refresh(provider) || reads_done >= max_reads {
        return false;
    }
    let cached = prompt.cached.min(prompt.input);
    let expiring = prompt.expiring.min(cached);
    if cached == 0 || expiring == 0 {
        return false;
    }
    let fresh_input = prompt.input.saturating_sub(cached) as f64;
    let cache_read = cached as f64;
    let write_ratio = match ttl {
        PromptCacheTtl::FiveMinutes => 1.25,
        PromptCacheTtl::OneHour => 2.0,
    };
    let call_units = fresh_input * 1.0 + cache_read * 0.1 + 5.0;
    let saving_units = (expiring as f64) * (write_ratio - 0.1);
    let next_reads = reads_done.saturating_add(1) as f64;
    call_units.is_finite() && saving_units.is_finite() && next_reads * call_units < saving_units
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many reads of `prompt` pay before its expiry is the cheaper end.
    fn reads(
        model: &str,
        prompt: CachedPrompt,
        ttl: PromptCacheTtl,
    ) -> Result<u32, CatalogPriceError> {
        let price = CatalogPrice::bundled("anthropic", model, None)?;
        let Some(refresh) = price.cache_refresh(prompt, ttl)? else {
            return Ok(0);
        };
        let (mut spent, mut reads) = (MoneyUsd::ZERO, 0);
        while refresh.pays_after(spent) && reads < 1_000 {
            spent = spent.checked_add(refresh.call)?;
            reads += 1;
        }
        Ok(reads)
    }

    fn all_cached(tokens: u64) -> CachedPrompt {
        CachedPrompt {
            input: tokens,
            cached: tokens,
            expiring: tokens,
        }
    }

    /// The bound follows each model's own rates: the write rate over the read
    /// rate, less one, and the hour's dearer write affords more reads.
    #[test]
    fn reads_stop_paying_where_each_models_own_rates_say() -> Result<(), CatalogPriceError> {
        use PromptCacheTtl::{FiveMinutes, OneHour};
        for (model, ttl, expected) in [
            // $0.30 read, $3.75 and $6 write: 11.5 and 19 reads' worth, less
            // the one output token each bills.
            ("claude-sonnet-4-6", FiveMinutes, 11),
            ("claude-sonnet-4-6", OneHour, 18),
            // $0.20 read, $5 and $8 write: 24 and 39.
            ("claude-opus-5-5", FiveMinutes, 23),
            ("claude-opus-5-5", OneHour, 38),
            // $0.25 read, $12.50 and $20 write: 49 and 79.
            ("claude-fable-5-1", FiveMinutes, 48),
            ("claude-fable-5-1", OneHour, 78),
        ] {
            let found = reads(model, all_cached(100_000), ttl)?;
            assert_eq!(found, expected, "{model} {ttl:?}");
        }
        Ok(())
    }

    /// Input no cache holds is billed again by every read, and tokens that do
    /// not expire with the conversation save nothing.
    #[test]
    fn uncached_input_and_a_longer_lived_prefix_leave_fewer_reads() -> Result<(), CatalogPriceError>
    {
        let ttl = PromptCacheTtl::FiveMinutes;
        let prompt = |input, expiring| CachedPrompt {
            input,
            cached: 100_000,
            expiring,
        };
        // $0.345 saved; $0.030015 a read, and $0.060015 with 10k fresh tokens.
        assert_eq!(
            reads("claude-sonnet-4-6", prompt(100_000, 100_000), ttl)?,
            11
        );
        assert_eq!(
            reads("claude-sonnet-4-6", prompt(110_000, 100_000), ttl)?,
            5
        );
        // Half of it expires: $0.1725 saved.
        assert_eq!(reads("claude-sonnet-4-6", prompt(100_000, 50_000), ttl)?, 5);
        assert_eq!(reads("claude-sonnet-4-6", prompt(100_000, 5_000), ttl)?, 0);
        Ok(())
    }

    #[test]
    fn a_price_that_shows_no_saving_allows_no_read() -> Result<(), CatalogPriceError> {
        let reads = |cost: serde_json::Value, prompt| {
            let price = CatalogPrice {
                cost: super::super::CostTable::Owned(std::sync::Arc::new(cost)),
                output_limit: None,
                anthropic_hours: false,
            };
            let hour = price.cache_refresh(prompt, PromptCacheTtl::OneHour)?;
            let short = price.cache_refresh(prompt, PromptCacheTtl::FiveMinutes)?;
            Ok::<_, CatalogPriceError>((short.is_some(), hour.is_some()))
        };
        let full = all_cached(100_000);
        let cost = |read: Option<f64>, write: Option<f64>| serde_json::json!({"input":3,"output":15,"cache_read":read,"cache_write":write});
        assert_eq!(reads(cost(Some(0.3), Some(3.75)), full)?, (true, true));
        for (read, write) in [
            (None, Some(3.75)),
            (Some(0.3), None),
            (Some(0.0), Some(3.75)),
            (Some(0.3), Some(0.0)),
            (Some(3.0), Some(3.0)),
            (Some(2.0), Some(3.0)),
        ] {
            let found = reads(cost(read, write), full)?;
            assert_eq!(found, (false, false), "{read:?} {write:?}");
            let price = CatalogPrice {
                cost: super::super::CostTable::Owned(std::sync::Arc::new(cost(read, write))),
                output_limit: None,
                anthropic_hours: false,
            };
            let plan = price.cache_refresh_plan(full, PromptCacheTtl::FiveMinutes)?;
            assert_eq!(
                matches!(plan, CacheRefreshPlan::MissingCacheRates),
                read.is_none() || write.is_none(),
                "{read:?} {write:?}"
            );
        }
        // Nothing was cached: the prompt is below the provider's minimum.
        let uncached = CachedPrompt {
            input: 900,
            cached: 0,
            expiring: 0,
        };
        assert_eq!(
            reads(cost(Some(0.3), Some(3.75)), uncached)?,
            (false, false)
        );
        assert!(matches!(
            reads(cost(Some(-0.3), Some(3.75)), full),
            Err(CatalogPriceError::Invalid)
        ));
        assert!(CatalogPrice::bundled("anthropic", "no-such-model", None).is_err());
        Ok(())
    }

    /// Each read reserves what a miss would bill: every token written again at
    /// the dearest rate.
    #[test]
    fn a_reads_ceiling_covers_a_prompt_that_already_expired() -> Result<(), CatalogPriceError> {
        let price = CatalogPrice::bundled("anthropic", "claude-sonnet-4-6", None)?;
        let refresh = price
            .cache_refresh(all_cached(100_000), PromptCacheTtl::FiveMinutes)?
            .ok_or(CatalogPriceError::Missing)?;
        // 100k at the hour's $6, and one output token at $15.
        assert!((refresh.ceiling().amount() - 0.600_015).abs() < 1e-9);
        Ok(())
    }

    #[test]
    fn unpriced_anthropic_fallback_follows_cautious_ratios_and_caps() {
        let count = |provider, prompt, ttl, max_reads| {
            let mut done = 0;
            while anthropic_fallback_cache_refresh(provider, prompt, ttl, done, max_reads) {
                done += 1;
            }
            done
        };
        // 100% cached: capped at max_reads for both 5m and 1h; uncapped yields 11 / 18.
        for ttl in [PromptCacheTtl::FiveMinutes, PromptCacheTtl::OneHour] {
            assert_eq!(count("anthropic", all_cached(100_000), ttl, 6), 6);
            assert_eq!(
                count("google-vertex-anthropic", all_cached(100_000), ttl, 6),
                6
            );
            assert_eq!(count("vertex-anthropic", all_cached(100_000), ttl, 6), 6);
        }
        assert_eq!(
            count(
                "anthropic",
                all_cached(100_000),
                PromptCacheTtl::FiveMinutes,
                24
            ),
            11
        );
        assert_eq!(
            count(
                "anthropic",
                all_cached(100_000),
                PromptCacheTtl::OneHour,
                24
            ),
            18
        );
        // 50% expiring (5m): 5 reads; fresh-input dilution (10k fresh): 5 reads.
        let half_expiring = CachedPrompt {
            input: 100_000,
            cached: 100_000,
            expiring: 50_000,
        };
        assert_eq!(
            count("anthropic", half_expiring, PromptCacheTtl::FiveMinutes, 6),
            5
        );
        let diluted = CachedPrompt {
            input: 110_000,
            cached: 100_000,
            expiring: 100_000,
        };
        assert_eq!(
            count("anthropic", diluted, PromptCacheTtl::FiveMinutes, 6),
            5
        );
        // Zero cached or zero expiring -> 0 reads.
        let zero = CachedPrompt {
            input: 900,
            cached: 0,
            expiring: 0,
        };
        assert_eq!(count("anthropic", zero, PromptCacheTtl::OneHour, 6), 0);
        // Non-Anthropic providers never use Anthropic fallback ratios.
        for other in ["openai", "amazon-bedrock", "google"] {
            assert!(!supports_unpriced_cache_refresh(other));
            assert!(!anthropic_fallback_cache_refresh(
                other,
                all_cached(100_000),
                PromptCacheTtl::OneHour,
                0,
                6,
            ));
        }
    }
}
