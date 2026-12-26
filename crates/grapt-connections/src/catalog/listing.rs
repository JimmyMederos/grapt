//! Provider model listing filtering, validation, and default-model selection.
use super::{
    bundled_model, endpoint_provider, models, validate_listing, CatalogError, KeyProvider,
};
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
        let metadata = bundled_model(models(self.id)?, model)?;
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
            || !text_with_tools(&metadata)
            || metadata["limit"]["context"].as_u64().is_none_or(|n| n == 0)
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
        encode_row(row, "Azure deployment listing")
    }

    // A mixed gateway's model overrides may name a different protocol/base.
    // Keep those outside this connection's issuable listing until its adapter
    // is composed; one connection must not dispatch them over the wrong wire.
    pub fn supported_listing(self, bytes: &[u8]) -> Result<Vec<u8>, CatalogError> {
        let (mut listing, mut rows) = validate_listing(bytes)?;
        if self.id == "cloudflare-ai-gateway" {
            return self.cloudflare_listing();
        }
        let models = models(self.id)?;
        let endpoint = self.id == "custom" || endpoint_provider(self.id).is_some();
        let identity = if self.is_azure() && !endpoint {
            "catalog_model_id"
        } else {
            "id"
        };
        // Compact in place in wire order. A failed model decode must propagate.
        let mut kept = 0;
        for index in 0..rows.len() {
            let row = &rows[index];
            let Some(id) = row[identity].as_str() else {
                continue;
            };
            let metadata = bundled_model(models, id)?;
            let supported = if endpoint {
                // Explicit endpoints check the selected wire, independent of SDK defaults.
                (self.id == "custom"
                    || self.messages_model(id) == (self.family == Family::AnthropicMessages))
                    && capable(&metadata, row)
            } else {
                self.supports_catalog_model(id, &metadata)
            };
            if supported {
                rows.swap(kept, index);
                kept += 1;
            }
        }
        rows.truncate(kept);
        listing["data"] = Value::Array(rows);
        serde_json::to_vec(&listing).map_err(|error| {
            CatalogError::Encode(
                "provider model list cannot be encoded".into(),
                Arc::new(error),
            )
        })
    }

    fn supports_catalog_model(self, id: &str, metadata: &Value) -> bool {
        if self.is_azure() && metadata["id"].as_str() != Some(id) {
            return false;
        }
        if matches!(
            self.family,
            Family::GoogleGemini | Family::CohereChat | Family::VertexGemini
        ) && (metadata["tool_call"].as_bool() == Some(false)
            || metadata["modalities"]["output"]
                .as_array()
                .is_some_and(|items| !items.iter().any(|item| item == "text")))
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
        let metadata = bundled_model(models(self.id)?, model)?;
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
        encode_row(serde_json::json!({"id":model}), "Bedrock model listing")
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
        let metadata = bundled_model(models(self.id)?, model)?;
        let context = metadata["limit"]["context"]
            .as_u64()
            .filter(|v| *v > 0)
            .ok_or_else(|| {
                CatalogError::Refused("Vertex model has no known context limit".into())
            })?;
        if !text_with_tools(&metadata) {
            return Err(CatalogError::Refused(
                "choose a Vertex model that supports text and tools".into(),
            ));
        }
        let row = serde_json::json!({"id":model,"max_model_len":context});
        self.native_listing(model, &metadata, row, "Vertex model")
    }

    pub fn watsonx_listing(self, model: &str) -> Result<Vec<u8>, CatalogError> {
        if self.family != Family::WatsonxChat {
            return Err(CatalogError::Refused(
                "choose a native watsonx connection".into(),
            ));
        }
        let metadata = bundled_model(models(self.id)?, model)?;
        let context = metadata["limit"]["context"]
            .as_u64()
            .filter(|v| *v > 0)
            .ok_or_else(|| {
                CatalogError::Refused("choose a known watsonx model with a context limit".into())
            })?;
        if !text_with_tools(&metadata) {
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
        self.native_listing(model, &metadata, row, "watsonx model")
    }

    // These single-row listings have already established their limits, tools
    // and text output. Apply the same route check without decoding the model
    // twice more for supported_listing and default_model.
    fn native_listing(
        self,
        id: &str,
        metadata: &Value,
        row: Value,
        label: &str,
    ) -> Result<Vec<u8>, CatalogError> {
        let listing = encode_row(row, label)?;
        validate_listing(&listing)?;
        if !self.supports_catalog_model(id, metadata) {
            return Err(no_supported_model());
        }
        Ok(listing)
    }

    pub fn default_model(self, listing: &[u8]) -> Result<String, CatalogError> {
        let (_, rows) = validate_listing(listing)?;
        let models = models(self.id)?;
        // Prefer inexpensive Responses models over Chat Completions-only rows.
        let mut preferred: &[&str] = if self.id == "openai" {
            &[
                "gpt-4.1-nano",
                "gpt-4.1-mini",
                "gpt-4.1",
                "gpt-4o-mini",
                "gpt-4o",
            ]
        } else {
            &[]
        };
        let mut choice = None;
        for row in &rows {
            let Some(id) = row["id"].as_str() else {
                continue;
            };
            if let Some(rank) = preferred.iter().position(|name| *name == id) {
                choice = Some(id);
                preferred = &preferred[..rank];
            } else if choice.is_none() && runnable(&bundled_model(models, id)?, row) {
                choice = Some(id);
            }
            if choice.is_some() && preferred.is_empty() {
                break;
            }
        }
        choice.map(str::to_owned).ok_or_else(no_supported_model)
    }

    /// Whether `model` is listed with what a run needs: a known context
    /// limit, text output and tool calls.
    pub fn runs(self, listing: &[u8], model: &str) -> Result<bool, CatalogError> {
        let (_, rows) = validate_listing(listing)?;
        let metadata = bundled_model(models(self.id)?, model)?;
        Ok(rows
            .iter()
            .any(|row| row["id"].as_str() == Some(model) && runnable(&metadata, row)))
    }

    /// Whether a listed row can run a session before its window is known:
    /// text output and tool calls, as `runs` reads them.
    pub fn capable(self, row: &Value) -> Result<bool, CatalogError> {
        let models = models(self.id)?;
        let Some(id) = row["id"].as_str() else {
            return Ok(false);
        };
        Ok(capable(&bundled_model(models, id)?, row))
    }
}

fn encode_row(row: Value, label: &str) -> Result<Vec<u8>, CatalogError> {
    serde_json::to_vec(&serde_json::json!({"data":[row]})).map_err(|error| {
        CatalogError::Encode(format!("{label} cannot be encoded"), Arc::new(error))
    })
}

fn no_supported_model() -> CatalogError {
    CatalogError::Refused("provider lists no supported model with a known context limit".into())
}

fn text_with_tools(model: &Value) -> bool {
    model["limit"]["output"].as_u64().is_some_and(|n| n > 0)
        && model["tool_call"] == true
        && model["modalities"]["output"]
            .as_array()
            .is_some_and(|items| items.iter().any(|v| v == "text"))
}

fn runnable(model: &Value, row: &Value) -> bool {
    let context = model["limit"]["context"]
        .as_u64()
        .or_else(|| row["max_model_len"].as_u64())
        .or_else(|| row["max_input_tokens"].as_u64());
    context.is_some_and(|context| context > 0) && capable(model, row)
}

fn capable(model: &Value, row: &Value) -> bool {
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
