//! Canonical per-input options, committed with the user's prompt.
use super::*;
use std::num::NonZeroU32;

#[derive(Debug, Clone, Copy, Default)]
pub struct UserInputOptions<'a> {
    pub images: &'a [ArtifactRef],
    pub origin: UserInputOrigin,
    pub max_steps: Option<NonZeroU32>,
    pub max_budget_usd: Option<grapt_types::UsdLimit>,
    pub background_timeout: Option<grapt_types::BackgroundTimeout>,
}

impl UserInputOptions<'_> {
    pub(super) fn metadata(self) -> Result<Option<Value>, InboxError> {
        let mut metadata = images::metadata(self.images)?;
        if self.origin == UserInputOrigin::SeatStartup {
            metadata.get_or_insert_with(|| json!({}))["origin"] = json!("seat-startup");
        }
        if let Some(maximum) = self.max_steps {
            metadata.get_or_insert_with(|| json!({}))["maxSteps"] = json!(maximum.get());
        }
        if let Some(limit) = self.max_budget_usd {
            metadata.get_or_insert_with(|| json!({}))["maxBudgetUsd"] =
                json!(limit.amount().amount());
        }
        if let Some(limit) = self.background_timeout {
            metadata.get_or_insert_with(|| json!({}))["backgroundTimeoutMs"] = json!(limit.as_ms());
        }
        Ok(metadata)
    }
}

/// Missing is uncapped; a present malformed bound is always a refusal.
pub fn max_steps(metadata: Option<&Value>) -> Result<Option<NonZeroU32>, &'static str> {
    let Some(value) = metadata.and_then(|value| value.get("maxSteps")) else {
        return Ok(None);
    };
    value
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .and_then(NonZeroU32::new)
        .map(Some)
        .ok_or("maxSteps must be an integer from 1 to 4294967295")
}

#[derive(Debug, thiserror::Error)]
#[error("maxBudgetUsd must be a finite positive USD amount")]
pub struct InvalidUsdBudget;

/// Missing means uncapped. A malformed present cap is a refusal.
pub fn max_budget_usd(
    metadata: Option<&Value>,
) -> Result<Option<grapt_types::UsdLimit>, InvalidUsdBudget> {
    parse_usd_limit(metadata.and_then(|value| value.get("maxBudgetUsd")))
}

pub fn parse_usd_limit(
    value: Option<&Value>,
) -> Result<Option<grapt_types::UsdLimit>, InvalidUsdBudget> {
    let Some(value) = value else {
        return Ok(None);
    };
    value
        .as_f64()
        .and_then(grapt_types::UsdLimit::new)
        .map(Some)
        .ok_or(InvalidUsdBudget)
}

/// Missing uses the session's configured default; a malformed value is a refusal.
pub fn background_timeout(
    metadata: Option<&Value>,
) -> Result<Option<grapt_types::BackgroundTimeout>, &'static str> {
    let Some(value) = metadata.and_then(|value| value.get("backgroundTimeoutMs")) else {
        return Ok(None);
    };
    value
        .as_u64()
        .and_then(grapt_types::BackgroundTimeout::from_ms)
        .map(Some)
        .ok_or("backgroundTimeoutMs must be an integer from 1000 to 7200000")
}

/// Per-prompt execution limits parsed from a prompt request payload.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PromptLimits {
    pub max_steps: Option<NonZeroU32>,
    pub max_budget_usd: Option<grapt_types::UsdLimit>,
    pub background_timeout: Option<grapt_types::BackgroundTimeout>,
}

impl PromptLimits {
    /// Parse `metadata.maxSteps`, `maxBudgetUsd`, and `metadata.backgroundTimeoutMs`.
    pub fn parse(request: &Value) -> Result<Self, &'static str> {
        let metadata = request.get("metadata");
        Ok(Self {
            max_steps: max_steps(metadata)?,
            max_budget_usd: parse_usd_limit(request.get("maxBudgetUsd"))
                .map_err(|_| "maxBudgetUsd must be a finite positive USD amount")?,
            background_timeout: background_timeout(metadata)?,
        })
    }
}
