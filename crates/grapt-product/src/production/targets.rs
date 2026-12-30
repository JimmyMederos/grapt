//! Platform-owned target selection and read-only generation policy.
use super::{thinking, OutputLimitError, PlanRoute, ProductTargetAuthority};
use crate::providers::generation::PlatformTargets;
use crate::target_authority::TargetError;
use grapt_provider::ProtocolFamily;
use grapt_types::ResolvedModelTarget;
use std::sync::Arc;

/// The reasoning a selected model's account catalog row asks for.
fn codex_reasoning(row: Option<&grapt_platform::ConnectedModel>) -> grapt_provider::CodexReasoning {
    row.map_or_else(grapt_provider::CodexReasoning::default, |row| {
        grapt_provider::CodexReasoning {
            effort: effort_policy(Some(row), ProtocolFamily::ChatGptCodex),
            all_turns: row.responses_lite(),
            summary: row.summary_parameter(),
        }
    })
}

fn effort_policy(
    row: Option<&grapt_platform::ConnectedModel>,
    family: ProtocolFamily,
) -> grapt_provider::EffortPolicy {
    let Some(row) = row else {
        return Default::default();
    };
    let updates = match family {
        ProtocolFamily::ChatGptCodex => row.effort_updates(),
        ProtocolFamily::AnthropicMessages | ProtocolFamily::VertexAnthropic => {
            // Discovery supplies choices; the documented protocol gate controls placement.
            grapt_provider::supports_anthropic_effort_updates(row.provider(), row.id())
                && !row.variants().is_empty()
        }
        ProtocolFamily::GoogleGemini
        | ProtocolFamily::CohereChat
        | ProtocolFamily::VertexGemini
        | ProtocolFamily::OpenAiResponses
        | ProtocolFamily::OpenAiCompatible
        | ProtocolFamily::BedrockConverse
        | ProtocolFamily::WatsonxChat => false,
    };
    let mode = if updates {
        grapt_provider::EffortMode::Chronological
    } else if matches!(
        family,
        ProtocolFamily::AnthropicMessages
            | ProtocolFamily::VertexAnthropic
            | ProtocolFamily::ChatGptCodex
            | ProtocolFamily::WatsonxChat
            | ProtocolFamily::GoogleGemini
            | ProtocolFamily::VertexGemini
    ) && row
        .variants()
        .iter()
        .any(|value| grapt_provider::ReasoningEffort::parse(value.as_str()).is_some())
    {
        grapt_provider::EffortMode::Request
    } else {
        grapt_provider::EffortMode::Unavailable
    };
    grapt_provider::EffortPolicy {
        mode,
        default: row
            .default_variant()
            .and_then(|value| grapt_provider::ReasoningEffort::parse(value.as_str())),
    }
}

struct SelectedTargets {
    platform: Arc<PlatformTargets>,
    provider: grapt_types::ProviderId,
    protocol_family: ProtocolFamily,
    model: grapt_types::ModelId,
    variant: Option<grapt_types::ModelVariantId>,
}

impl ProductTargetAuthority for SelectedTargets {
    fn fallback_target(
        &self,
        target: &grapt_provider::fallback::FallbackTarget,
    ) -> Result<Arc<dyn ProductTargetAuthority>, TargetError> {
        self.platform
            .selected_coordinates(target.provider.clone(), target.model.clone(), None)
    }

    fn compatible_reasoning_replay(&self) -> grapt_provider::CompatibleReasoningReplay {
        self.platform
            .0
            .compatible_reasoning_replay_for(&self.provider, &self.model)
    }
    fn compatible_output_is_server_bounded(&self) -> bool {
        self.platform
            .0
            .compatible_output_is_server_bounded(&self.provider)
    }
    fn request_encoding(&self) -> grapt_provider::RequestEncoding {
        encoding(&self.platform.0, &self.provider)
    }
    fn image_input_supported(&self) -> bool {
        self.platform.0.inventory().is_some_and(|inventory| {
            inventory.available().iter().any(|row| {
                row.provider() == &self.provider && row.id() == &self.model && row.supports_images()
            })
        })
    }
    fn original_image_detail_supported(&self) -> bool {
        self.platform.0.inventory().is_some_and(|inventory| {
            inventory.available().iter().any(|row| {
                row.provider() == &self.provider
                    && row.id() == &self.model
                    && row.original_image_detail()
            })
        })
    }
    fn replay_endpoint(&self) -> Option<grapt_provider::ProviderEndpoint> {
        self.platform.endpoint_of(&self.provider)
    }
    fn context_tokens(&self) -> Option<u64> {
        self.platform
            .0
            .inventory()?
            .available()
            .iter()
            .find(|row| row.provider() == &self.provider && row.id() == &self.model)
            .and_then(|row| row.context())
    }

    fn model_output_limit(&self) -> Result<grapt_provider::MaxOutputTokens, OutputLimitError> {
        let inventory = self.platform.0.inventory();
        thinking::output_limit(inventory.as_ref().and_then(|inventory| {
            inventory
                .available()
                .iter()
                .find(|row| row.provider() == &self.provider && row.id() == &self.model)
        }))
    }

    fn output_bound(
        &self,
        requested: u32,
    ) -> Result<grapt_provider::MaxOutputTokens, OutputLimitError> {
        let inventory = self.platform.0.inventory();
        thinking::output_bound(
            inventory.as_ref().and_then(|inventory| {
                inventory
                    .available()
                    .iter()
                    .find(|row| row.provider() == &self.provider && row.id() == &self.model)
            }),
            requested,
        )
    }

    fn anthropic_thinking(&self) -> Option<grapt_provider::ThinkingConfig> {
        thinking::configuration(
            self.platform
                .0
                .inventory()?
                .available()
                .iter()
                .find(|row| row.provider() == &self.provider && row.id() == &self.model),
        )
    }

    fn effort_policy(&self) -> grapt_provider::EffortPolicy {
        self.platform
            .0
            .inventory()
            .map_or_else(Default::default, |inventory| {
                effort_policy(
                    inventory
                        .available()
                        .iter()
                        .find(|row| row.provider() == &self.provider && row.id() == &self.model),
                    self.protocol_family,
                )
            })
    }
    fn codex_reasoning(&self) -> grapt_provider::CodexReasoning {
        self.platform
            .0
            .inventory()
            .map_or_else(Default::default, |inventory| {
                codex_reasoning(
                    inventory
                        .available()
                        .iter()
                        .find(|row| row.provider() == &self.provider && row.id() == &self.model),
                )
            })
    }

    /// The family of the connection this selection actually resolved to, not
    /// the default connection's. A second provider reached over its own
    /// protocol must not be spoken to in the primary account's dialect.
    fn protocol_family(&self) -> ProtocolFamily {
        self.protocol_family
    }
    fn issue(&self) -> Result<ResolvedModelTarget, TargetError> {
        self.platform
            .0
            .issue_selected(&self.provider, &self.model, self.variant.as_ref())
            .map_err(TargetError::from)
    }
}

impl PlatformTargets {
    pub(crate) fn require_context(&self) -> Result<(), TargetError> {
        if self.context_tokens().is_some() {
            return Ok(());
        }
        Err(TargetError::Context {
            provider: self.0.provider().clone(),
            model: self.0.model().clone(),
        })
    }

    /// A Step chain captures its selection once. A later picker change cannot
    /// redirect a retry or a tool continuation already in progress.
    pub(crate) fn selected(
        self: &Arc<Self>,
        selection: &serde_json::Value,
    ) -> Result<Arc<dyn ProductTargetAuthority>, TargetError> {
        let provider = selection
            .get("providerID")
            .and_then(serde_json::Value::as_str)
            .and_then(grapt_types::ProviderId::new)
            .ok_or(TargetError::ProviderId)?;
        let model = selection
            .get("id")
            .and_then(serde_json::Value::as_str)
            .and_then(grapt_types::ModelId::new)
            .ok_or(TargetError::ModelId)?;
        let variant = selection
            .get("variant")
            .and_then(serde_json::Value::as_str)
            .filter(|value| *value != "default")
            .map(|value| grapt_types::ModelVariantId::new(value).ok_or(TargetError::VariantId))
            .transpose()?;
        self.selected_coordinates(provider, model, variant)
    }

    fn selected_coordinates(
        self: &Arc<Self>,
        provider: grapt_types::ProviderId,
        model: grapt_types::ModelId,
        variant: Option<grapt_types::ModelVariantId>,
    ) -> Result<Arc<dyn ProductTargetAuthority>, TargetError> {
        let protocol_family = self
            .0
            .protocol_family_for(&provider)
            .ok_or(TargetError::Connection)?;
        let inventory = self.0.inventory();
        let row = inventory.as_deref().and_then(|inventory| {
            inventory
                .available()
                .iter()
                .find(|row| row.provider() == &provider && row.id() == &model)
        });
        offered_variant(&model, row.map(|row| row.variants()), variant.as_ref())?;
        let selected = SelectedTargets {
            platform: Arc::clone(self),
            provider,
            protocol_family,
            model,
            variant,
        };
        if selected.context_tokens().is_none() {
            return Err(TargetError::Context {
                provider: selected.provider,
                model: selected.model,
            });
        }
        Ok(Arc::new(selected))
    }
}

/// A variant the model's inventory row no longer lists is refused, not run
/// at the provider default. Without a row there is nothing to check against.
fn offered_variant(
    model: &grapt_types::ModelId,
    offered: Option<&[grapt_types::ModelVariantId]>,
    variant: Option<&grapt_types::ModelVariantId>,
) -> Result<(), TargetError> {
    match (offered, variant) {
        (Some(offered), Some(variant)) if !offered.contains(variant) => Err(TargetError::Variant {
            model: model.clone(),
            variant: variant.clone(),
            offered: offered.to_vec(),
        }),
        _ => Ok(()),
    }
}

impl ProductTargetAuthority for PlatformTargets {
    fn compatible_reasoning_replay(&self) -> grapt_provider::CompatibleReasoningReplay {
        self.0
            .compatible_reasoning_replay_for(self.0.provider(), self.0.model())
    }
    fn compatible_output_is_server_bounded(&self) -> bool {
        self.0
            .compatible_output_is_server_bounded(self.0.provider())
    }
    fn request_encoding(&self) -> grapt_provider::RequestEncoding {
        encoding(&self.0, self.0.provider())
    }
    fn image_input_supported(&self) -> bool {
        self.0.inventory().is_some_and(|inventory| {
            inventory.available().iter().any(|row| {
                row.provider() == self.0.provider()
                    && row.id() == self.0.model()
                    && row.supports_images()
            })
        })
    }
    fn original_image_detail_supported(&self) -> bool {
        self.0.inventory().is_some_and(|inventory| {
            inventory.available().iter().any(|row| {
                row.provider() == self.0.provider()
                    && row.id() == self.0.model()
                    && row.original_image_detail()
            })
        })
    }
    fn replay_endpoint(&self) -> Option<grapt_provider::ProviderEndpoint> {
        self.endpoint_of(self.0.provider())
    }
    fn context_tokens(&self) -> Option<u64> {
        self.0
            .inventory()?
            .available()
            .iter()
            .find(|row| row.provider() == self.0.provider() && row.id() == self.0.model())
            .and_then(|row| row.context())
    }

    fn model_output_limit(&self) -> Result<grapt_provider::MaxOutputTokens, OutputLimitError> {
        let inventory = self.0.inventory();
        thinking::output_limit(inventory.as_ref().and_then(|inventory| {
            inventory
                .available()
                .iter()
                .find(|row| row.provider() == self.0.provider() && row.id() == self.0.model())
        }))
    }

    fn output_bound(
        &self,
        requested: u32,
    ) -> Result<grapt_provider::MaxOutputTokens, OutputLimitError> {
        let inventory = self.0.inventory();
        thinking::output_bound(
            inventory.as_ref().and_then(|inventory| {
                inventory
                    .available()
                    .iter()
                    .find(|row| row.provider() == self.0.provider() && row.id() == self.0.model())
            }),
            requested,
        )
    }

    fn anthropic_thinking(&self) -> Option<grapt_provider::ThinkingConfig> {
        thinking::configuration(
            self.0
                .inventory()?
                .available()
                .iter()
                .find(|row| row.provider() == self.0.provider() && row.id() == self.0.model()),
        )
    }

    fn effort_policy(&self) -> grapt_provider::EffortPolicy {
        self.0
            .inventory()
            .map_or_else(Default::default, |inventory| {
                effort_policy(
                    inventory.available().iter().find(|row| {
                        row.provider() == self.0.provider() && row.id() == self.0.model()
                    }),
                    self.0.protocol_family(),
                )
            })
    }
    fn codex_reasoning(&self) -> grapt_provider::CodexReasoning {
        self.0
            .inventory()
            .map_or_else(Default::default, |inventory| {
                codex_reasoning(
                    inventory.available().iter().find(|row| {
                        row.provider() == self.0.provider() && row.id() == self.0.model()
                    }),
                )
            })
    }

    fn protocol_family(&self) -> ProtocolFamily {
        self.0.protocol_family()
    }

    fn issue(&self) -> Result<ResolvedModelTarget, TargetError> {
        self.0.issue().map_err(TargetError::from)
    }
}

impl PlanRoute {
    pub(super) fn switch_fallback(
        &mut self,
        target: &grapt_provider::fallback::FallbackTarget,
    ) -> bool {
        let Ok(targets) = self.targets.fallback_target(target) else {
            return false;
        };
        self.family = targets.protocol_family();
        self.first_target = None;
        self.targets = targets;
        true
    }
}

fn encoding(
    targets: &grapt_platform::ProviderTargetAuthority,
    provider: &grapt_types::ProviderId,
) -> grapt_provider::RequestEncoding {
    grapt_provider::RequestEncoding::new(
        targets
            .compatible_protocol_for(provider)
            .unwrap_or(grapt_provider::CompatibleProtocol::OpenAi),
        targets.cloudflare_for(provider).cloned(),
        targets.watsonx_project_for(provider).cloned(),
    )
}

#[cfg(test)]
#[test]
fn a_stale_effort_is_refused_naming_the_offered_ones() -> Result<(), Box<dyn std::error::Error>> {
    let id = |raw| grapt_types::ModelVariantId::new(raw).ok_or("variant");
    let model = grapt_types::ModelId::new("model").ok_or("model")?;
    let offered = [id("low")?, id("high")?];
    let refusal = offered_variant(&model, Some(&offered), Some(&id("ultra")?)).err();
    let refusal = refusal.ok_or("a stale effort ran at the provider default")?;
    assert!(refusal.to_string().contains("'ultra'") && refusal.to_string().contains("low, high"));
    assert!(offered_variant(&model, Some(&offered), Some(&id("high")?)).is_ok());
    assert!(offered_variant(&model, None, Some(&id("ultra")?)).is_ok());
    Ok(())
}
