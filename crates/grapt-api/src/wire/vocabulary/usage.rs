//! Usage recorded on this device, by UTC day and model, read from local Session accounting.
use super::prelude::*;

/// The most days one read covers.
pub const MAX_USAGE_DAYS: usize = 366;
/// The most model rows one day carries; the rest are folded into one row.
pub const MAX_USAGE_DAY_MODELS: usize = 32;

closed_object! { named pub struct UsageModelDayDto => "inline:usage-model-day" {
    required model: BoundedString<256> => "model",
    required calls: NonNegativeU64 => "calls",
    required priced: NonNegativeU64 => "priced",
    required missing_usage: NonNegativeU64 => "missingUsage",
    required cache_read: NonNegativeU64 => "cacheRead",
    optional cache_write: NonNegativeU64 => "cacheWrite",
    required other_input: NonNegativeU64 => "otherInput",
    required output: NonNegativeU64 => "output",
    required estimated_usd: FiniteF64 => "estimatedUsd",
} }
closed_object! { pub struct UsageDayDto => "inline:usage-day" {
    required date: BoundedString<10> => "date",
    required models: BoundedVec<UsageModelDayDto, MAX_USAGE_DAY_MODELS> => "models",
} }
closed_object! { pub struct UsageDaysResponseDto => "inline:usage-days-response" {
    required from: BoundedString<10> => "from",
    required to: BoundedString<10> => "to",
    required sessions: NonNegativeU64 => "sessions",
    required unreadable: NonNegativeU64 => "unreadable",
    required undated: NonNegativeU64 => "undated",
    required truncated: bool => "truncated",
    required days: BoundedVec<UsageDayDto, MAX_USAGE_DAYS> => "days",
} }
