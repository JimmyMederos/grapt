//! Coding-request thinking policy. Model discovery remains platform-owned.
//!
//! Adaptive thinking with summarized display.
//! Copyright 2023-2026 SpaceXAI. Apache-2.0.
//! Modified by Grapt: discovery-gated selection and a finite legacy budget.

use grapt_platform::{AnthropicThinkingMode, ConnectedModel};
use grapt_provider::{MaxOutputTokens, ThinkingConfig};

use crate::target_authority::OutputLimitError;

pub(super) fn configuration(row: Option<&ConnectedModel>) -> Option<ThinkingConfig> {
    Some(match row?.anthropic_thinking()? {
        AnthropicThinkingMode::Adaptive => ThinkingConfig::Adaptive,
        // Keep the established reasoning depth; bounded() fits it within the
        // selected model's total output ceiling before request construction.
        AnthropicThinkingMode::Manual => ThinkingConfig::Enabled {
            budget_tokens: 2048,
        },
    })
}

/// Read the canonical catalog value; a DTO's display fallback is not capacity.
pub(super) fn output_limit(
    row: Option<&ConnectedModel>,
) -> Result<MaxOutputTokens, OutputLimitError> {
    let metadata = row.ok_or(OutputLimitError::MissingModel)?.metadata();
    let value = match metadata.pointer("/limit/output") {
        None | Some(serde_json::Value::Null) => return Err(OutputLimitError::MissingLimit),
        Some(value) => value,
    };
    let tokens = value
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .ok_or(OutputLimitError::InvalidLimit)?;
    MaxOutputTokens::new(tokens).ok_or(OutputLimitError::ZeroLimit)
}

/// Missing capacity leaves the caller's explicit budget intact; malformed capacity refuses.
pub(super) fn output_bound(
    row: Option<&ConnectedModel>,
    requested: u32,
) -> Result<MaxOutputTokens, OutputLimitError> {
    let row = row.ok_or(OutputLimitError::MissingModel)?;
    let bound = match row.metadata().pointer("/limit/output") {
        None | Some(serde_json::Value::Null) => requested,
        Some(_) => requested.min(output_limit(Some(row))?.value()),
    };
    MaxOutputTokens::new(bound).ok_or(OutputLimitError::ZeroBudget)
}

/// Manual thinking shares max_tokens with the answer. Never emit an invalid
/// sub-minimum budget or silently disable a selected model's thinking mode.
pub(super) fn bounded(
    thinking: Option<ThinkingConfig>,
    max_tokens: MaxOutputTokens,
) -> Result<Option<ThinkingConfig>, OutputLimitError> {
    Ok(match thinking {
        Some(ThinkingConfig::Enabled { budget_tokens }) => {
            let budget_tokens = budget_tokens.min(max_tokens.value().saturating_sub(1));
            if budget_tokens < 1024 {
                return Err(OutputLimitError::ThinkingBudget);
            }
            Some(ThinkingConfig::Enabled { budget_tokens })
        }
        other => other,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn model(output: Option<serde_json::Value>) -> Result<grapt_platform::ModelInventory, String> {
        let mut catalog = json!({"anthropic":{"id":"anthropic","models":{
            "claude-sonnet-4-5":{"id":"claude-sonnet-4-5","limit":{"context":200000}}
        }}});
        if let Some(output) = output {
            catalog["anthropic"]["models"]["claude-sonnet-4-5"]["limit"]["output"] = output;
        }
        grapt_platform::ModelInventory::first_run(
            catalog,
            json!({"data":[{"id":"claude-sonnet-4-5"}]}),
            "anthropic",
            "models.dev-anthropic",
            "anthropic-messages",
        )
        .map_err(|error| error.to_string())
    }

    #[test]
    fn catalog_output_is_positive_and_representable_without_fabricating_capacity(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for tokens in [1025, 4096, 32000, 64000, 128000] {
            let inventory = model(Some(json!(tokens)))?;
            assert_eq!(output_limit(inventory.available().first())?.value(), tokens);
        }
        // Server-discovered rows (e.g. vLLM/Ollama/LM Studio) store `"output": null`
        // when the listing omits max_completion_tokens; classify that as MissingLimit.
        let null_limit = model(Some(json!(null)))?;
        assert!(matches!(
            output_limit(null_limit.available().first()),
            Err(OutputLimitError::MissingLimit)
        ));
        let zero_limit = model(Some(json!(0)))?;
        assert!(matches!(
            output_limit(zero_limit.available().first()),
            Err(OutputLimitError::ZeroLimit)
        ));
        for invalid in [json!(-1), json!("64000"), json!(64000.5), json!(u64::MAX)] {
            let inventory = model(Some(invalid))?;
            assert!(matches!(
                output_limit(inventory.available().first()),
                Err(OutputLimitError::InvalidLimit)
            ));
        }
        let missing = model(None)?;
        assert!(matches!(
            output_limit(missing.available().first()),
            Err(OutputLimitError::MissingLimit)
        ));
        assert!(matches!(
            output_limit(None),
            Err(OutputLimitError::MissingModel)
        ));
        Ok(())
    }

    #[test]
    fn thinking_and_answer_share_the_catalog_ceiling() -> Result<(), Box<dyn std::error::Error>> {
        for (total, expected) in [(1025, 1024), (2048, 2047), (4096, 2048), (64000, 2048)] {
            let limit = MaxOutputTokens::new(total).ok_or("output limit")?;
            assert_eq!(
                bounded(
                    Some(ThinkingConfig::Enabled {
                        budget_tokens: 2048
                    }),
                    limit
                )?,
                Some(ThinkingConfig::Enabled {
                    budget_tokens: expected
                })
            );
            assert_eq!(
                bounded(Some(ThinkingConfig::Adaptive), limit)?,
                Some(ThinkingConfig::Adaptive)
            );
            assert_eq!(bounded(None, limit)?, None);
        }
        for total in [1, 1024] {
            assert!(bounded(
                Some(ThinkingConfig::Enabled {
                    budget_tokens: 2048
                }),
                MaxOutputTokens::new(total).ok_or("output limit")?
            )
            .is_err());
        }
        Ok(())
    }
}
