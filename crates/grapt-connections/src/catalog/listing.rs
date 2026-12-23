//! Provider model listing filtering, validation, and default-model selection.
use super::{endpoint_provider, snapshot, validate_listing, CatalogError, KeyProvider};
use crate::store::Family;
use serde_json::Value;
use std::sync::Arc;

impl KeyProvider {
    /// An Azure deployment is an account-local alias, not a catalog model ID.
    /// Admit only the selected native Responses model; mixed Foundry routes
    /// need their own setup rather than inheriting this connection's wire.
    pub fn azure_listing(self, deployment: &str, model: &str) -> Result<Vec<u8>, CatalogError> {
        if !self.is_azure()
            || deployment.is_empty()
            || deployment.len() > 256
            || deployment.chars().any(char::is_control)
        {
            return Err(CatalogError::Refused(
                "invalid Azure deployment name".into(),
            ));
        }
        let metadata = &snapshot()?[self.id]["models"][model];
        if model.is_empty()
            || model.len() > 256
            || metadata["id"].as_str() != Some(model)
            || metadata["provider"]["npm"]
                .as_str()
                .is_some_and(|sdk| sdk != self.sdk)
            || metadata["provider"]["api"].is_string()
            || metadata["provider"]["shape"]
                .as_str()
                .is_some_and(|shape| shape != "responses")
            || metadata["tool_call"].as_bool() != Some(true)
            || !metadata["modalities"]["output"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item.as_str() == Some("text")))
            || metadata["limit"]["context"]
                .as_u64()
                .is_none_or(|value| value == 0)
            || metadata["limit"]["output"]
                .as_u64()
                .is_none_or(|value| value == 0)
        {
            return Err(CatalogError::Refused(
                "select an Azure Responses model with known limits and tools".into(),
            ));
        }
        let mut row = serde_json::json!({
            "id": deployment,
            "catalog_model_id": model,
            "max_model_len": metadata["limit"]["context"],
        });
        if let Some(options) = metadata["reasoning_options"].as_array() {
            let efforts: Vec<Value> = options
                .iter()
                .filter(|option| option["type"] == "effort")
                .filter_map(|option| option["values"].as_array())
                .flatten()
                .map(|effort| serde_json::json!({"effort":effort}))
                .collect();
            row["supported_reasoning_levels"] = efforts.into();
        }
        serde_json::to_vec(&serde_json::json!({"data":[row]})).map_err(|error| {
            CatalogError::Encode(
                "Azure deployment listing cannot be encoded".into(),
                Arc::new(error),
            )
        })
    }

    // A mixed gateway's model overrides may name a different protocol/base.
    // Keep those outside this connection's issuable listing until its adapter
    // is composed; one connection must not dispatch them over the wrong wire.
    pub fn supported_listing(self, bytes: &[u8]) -> Result<Vec<u8>, CatalogError> {
        validate_listing(bytes)?;
        if self.id == "cloudflare-ai-gateway" {
            return self.cloudflare_listing();
        }
        // Explicit endpoints check their selected model on this route;
        // catalog SDK defaults cannot override the verified coordinates. A
        // connection publishes only the models it can run on the wire it
        // checked: a mixed endpoint serves each model on one wire, and a row
        // that says it takes no tools or returns no text runs nowhere.
        if self.id == "custom" || endpoint_provider(self.id).is_some() {
            let messages = self.family == Family::AnthropicMessages;
            let models = &snapshot()?[self.id]["models"];
            let mut listing: Value = serde_json::from_slice(bytes).map_err(|error| {
                CatalogError::Parse(
                    "provider model list is invalid".into(),
                    Some(Arc::new(error)),
                )
            })?;
            listing["data"]
                .as_array_mut()
                .ok_or_else(|| CatalogError::Parse("provider model list is invalid".into(), None))?
                .retain(|row| {
                    row["id"].as_str().is_some_and(|id| {
                        self.id == "custom" || self.messages_model(id) == messages
                    }) && capable(models, row)
                });
            return serde_json::to_vec(&listing).map_err(|error| {
                CatalogError::Encode(
                    "provider model list cannot be encoded".into(),
                    Arc::new(error),
                )
            });
        }
        let mut listing: Value = serde_json::from_slice(bytes).map_err(|error| {
            CatalogError::Parse(
                "provider model list is invalid".into(),
                Some(Arc::new(error)),
            )
        })?;
        let models = &snapshot()?[self.id]["models"];
        listing["data"]
            .as_array_mut()
            .ok_or_else(|| CatalogError::Parse("provider model list is invalid".into(), None))?
            .retain(|row| {
                let identity = if self.is_azure() {
                    "catalog_model_id"
                } else {
                    "id"
                };
                let Some(id) = row[identity].as_str() else {
                    return false;
                };
                let metadata = &models[id];
                if self.is_azure() && metadata["id"].as_str() != Some(id) {
                    return false;
                }
                if matches!(
                    self.family,
                    Family::GoogleGemini | Family::CohereChat | Family::VertexGemini
                ) && (metadata["tool_call"].as_bool() == Some(false)
                    || metadata["modalities"]["output"]
                        .as_array()
                        .is_some_and(|items| {
                            !items.iter().any(|item| item.as_str() == Some("text"))
                        }))
                {
                    return false;
                }
                metadata["provider"]["npm"]
                    .as_str()
                    .is_none_or(|sdk| sdk == self.sdk)
                    && metadata["provider"]["api"].as_str().is_none_or(|base| {
                        base.trim_end_matches('/') == self.base.trim_end_matches('/')
                            || (self.family == Family::CohereChat
                                && base.trim_end_matches('/') == format!("{}/v2", self.base))
                    })
            });
        serde_json::to_vec(&listing).map_err(|error| {
            CatalogError::Encode(
                "provider model list cannot be encoded".into(),
                Arc::new(error),
            )
        })
    }

    pub fn bedrock_listing(self, model: &str) -> Result<Vec<u8>, CatalogError> {
        if self.family != Family::BedrockConverse
            || model.is_empty()
            || model.len() > 256
            || model.chars().any(char::is_control)
        {
            return Err(CatalogError::Refused(
                "invalid Bedrock model identity".into(),
            ));
        }
        let metadata = &snapshot()?[self.id]["models"][model];
        if metadata["provider"]["npm"]
            .as_str()
            .is_some_and(|sdk| sdk != self.sdk)
            || metadata["provider"]["api"].as_str().is_some()
            || metadata["tool_call"].as_bool() == Some(false)
            || metadata["limit"]["context"].as_u64().is_none_or(|n| n == 0)
            || metadata["limit"]["output"].as_u64().is_none_or(|n| n == 0)
        {
            return Err(CatalogError::Refused(
                "select a Bedrock model with known context and output limits".into(),
            ));
        }
        serde_json::to_vec(&serde_json::json!({"data":[{"id":model}]})).map_err(|error| {
            CatalogError::Encode(
                "Bedrock model listing cannot be encoded".into(),
                Arc::new(error),
            )
        })
    }

    /// Admit one known native model for this Vertex publisher.
    pub fn vertex_listing(self, model: &str) -> Result<Vec<u8>, CatalogError> {
        if !self.family.is_vertex()
            || model.is_empty()
            || model.len() > 256
            || !model.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || b"-_.".contains(&b)
                    || (self.family == Family::VertexAnthropic && b == b'@')
            })
        {
            return Err(CatalogError::Refused(
                "choose a known native Vertex model".into(),
            ));
        }
        let metadata = &snapshot()?[self.id]["models"][model];
        let context = metadata["limit"]["context"]
            .as_u64()
            .filter(|v| *v > 0)
            .ok_or_else(|| {
                CatalogError::Refused("Vertex model has no known context limit".into())
            })?;
        if metadata["limit"]["output"].as_u64().is_none_or(|v| v == 0)
            || metadata["tool_call"] != true
            || !metadata["modalities"]["output"]
                .as_array()
                .is_some_and(|items| items.iter().any(|v| v == "text"))
        {
            return Err(CatalogError::Refused(
                "choose a Vertex model that supports text and tools".into(),
            ));
        }
        let listing =
            serde_json::to_vec(&serde_json::json!({"data":[{"id":model,"max_model_len":context}]}))
                .map_err(|error| {
                    CatalogError::Encode("Vertex model cannot be encoded".into(), Arc::new(error))
                })?;
        let supported = self.supported_listing(&listing)?;
        if self.default_model(&supported)? != model {
            return Err(CatalogError::Refused(
                "Vertex model uses an unsupported native protocol".into(),
            ));
        }
        Ok(supported)
    }

    pub fn watsonx_listing(self, model: &str) -> Result<Vec<u8>, CatalogError> {
        if self.family != Family::WatsonxChat {
            return Err(CatalogError::Refused(
                "choose a native watsonx connection".into(),
            ));
        }
        let metadata = &snapshot()?[self.id]["models"][model];
        let context = metadata["limit"]["context"]
            .as_u64()
            .filter(|v| *v > 0)
            .ok_or_else(|| {
                CatalogError::Refused("choose a known watsonx model with a context limit".into())
            })?;
        if metadata["limit"]["output"].as_u64().is_none_or(|v| v == 0)
            || metadata["tool_call"] != true
            || !metadata["modalities"]["output"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|v| v == "text"))
        {
            return Err(CatalogError::Refused(
                "choose a watsonx model that supports text and tools".into(),
            ));
        }
        let mut row = serde_json::json!({"id":model,"max_model_len":context});
        if let Some(options) = metadata["reasoning_options"].as_array() {
            let mut levels = Vec::new();
            for option in options.iter().filter(|option| option["type"] == "effort") {
                for value in option["values"].as_array().ok_or_else(|| {
                    CatalogError::Parse("watsonx effort options are invalid".into(), None)
                })? {
                    let effort = value
                        .as_str()
                        .filter(|v| matches!(*v, "low" | "medium" | "high"))
                        .ok_or_else(|| {
                            CatalogError::Refused("watsonx effort option is unsupported".into())
                        })?;
                    levels.push(serde_json::json!({"effort":effort}));
                }
            }
            if !levels.is_empty() {
                row["supported_reasoning_levels"] = levels.into();
            }
        }
        let bytes = serde_json::to_vec(&serde_json::json!({"data":[row]})).map_err(|error| {
            CatalogError::Encode("watsonx model cannot be encoded".into(), Arc::new(error))
        })?;
        let supported = self.supported_listing(&bytes)?;
        if self.default_model(&supported)? != model {
            return Err(CatalogError::Refused(
                "watsonx model uses an unsupported native protocol".into(),
            ));
        }
        Ok(supported)
    }

    pub fn default_model(self, listing: &[u8]) -> Result<String, CatalogError> {
        validate_listing(listing)?;
        let listing: Value = serde_json::from_slice(listing).map_err(|error| {
            CatalogError::Parse(
                "provider model list is invalid".into(),
                Some(Arc::new(error)),
            )
        })?;
        let rows = listing["data"]
            .as_array()
            .ok_or_else(|| CatalogError::Parse("provider model list is invalid".into(), None))?;
        let models = &snapshot()?[self.id]["models"];
        if self.id == "openai" {
            // Old Chat Completions-only models can still appear in /models.
            // Prefer an inexpensive model that supports the Responses route.
            for preferred in [
                "gpt-4.1-nano",
                "gpt-4.1-mini",
                "gpt-4.1",
                "gpt-4o-mini",
                "gpt-4o",
            ] {
                if rows.iter().any(|row| row["id"].as_str() == Some(preferred)) {
                    return Ok(preferred.into());
                }
            }
        }
        rows.iter()
            .find(|row| runnable(models, row))
            .and_then(|row| row["id"].as_str())
            .map(str::to_owned)
            .ok_or_else(|| {
                CatalogError::Refused(
                    "provider lists no supported model with a known context limit".into(),
                )
            })
    }

    /// Whether `model` is listed with what a run needs: a known context
    /// limit, text output and tool calls.
    pub fn runs(self, listing: &[u8], model: &str) -> Result<bool, CatalogError> {
        validate_listing(listing)?;
        let listing: Value = serde_json::from_slice(listing).map_err(|error| {
            CatalogError::Parse(
                "provider model list is invalid".into(),
                Some(Arc::new(error)),
            )
        })?;
        let models = &snapshot()?[self.id]["models"];
        Ok(listing["data"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["id"].as_str() == Some(model) && runnable(models, row))
        }))
    }

    /// Whether a listed row can run a session before its window is known:
    /// text output and tool calls, as `runs` reads them.
    pub fn capable(self, row: &Value) -> Result<bool, CatalogError> {
        Ok(capable(&snapshot()?[self.id]["models"], row))
    }
}

fn runnable(models: &Value, row: &Value) -> bool {
    let Some(id) = row["id"].as_str() else {
        return false;
    };
    let context = models[id]["limit"]["context"]
        .as_u64()
        .or_else(|| row["max_model_len"].as_u64())
        .or_else(|| row["max_input_tokens"].as_u64());
    context.is_some_and(|context| context > 0) && capable(models, row)
}

fn capable(models: &Value, row: &Value) -> bool {
    let Some(id) = row["id"].as_str() else {
        return false;
    };
    let model = &models[id];
    // What the live row states about its request surface and output wins
    // over the bundled catalogue, as the model inventory reads it.
    let output = grapt_login::key::stated_modalities(row, "output")
        .or_else(|| model["modalities"]["output"].as_array());
    let text = output.is_none_or(|items| items.iter().any(|item| item.as_str() == Some("text")));
    let tools = match row["supported_parameters"].as_array() {
        Some(names) => names.iter().any(|name| name.as_str() == Some("tools")),
        None => model["tool_call"].as_bool() != Some(false),
    };
    text && tools
}
