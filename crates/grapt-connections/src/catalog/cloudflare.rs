//! Gateway listings retain only the selected model provider's bundled rows.
use super::*;
use grapt_types::cloudflare::{CloudflareGatewayScope, CloudflareWire};

impl KeyProvider {
    pub fn connection_stem(self) -> String {
        match self.cloudflare {
            Some(provider) => format!("{}-{}", self.id, provider.as_str()),
            None => self.id.into(),
        }
    }
    pub fn with_cloudflare(mut self, scope: &CloudflareGatewayScope) -> Result<Self, CatalogError> {
        if self.id != "cloudflare-ai-gateway" {
            return Err(CatalogError::Refused(
                "gateway coordinates apply only to Cloudflare AI Gateway".into(),
            ));
        }
        self.cloudflare = Some(scope.provider());
        self.family = match scope.wire() {
            CloudflareWire::Responses => Family::OpenaiResponses,
            CloudflareWire::Messages => Family::AnthropicMessages,
            CloudflareWire::Chat => Family::OpenaiCompatible,
        };
        Ok(self)
    }

    pub fn cloudflare_listing(self) -> Result<Vec<u8>, CatalogError> {
        let provider = self
            .cloudflare
            .ok_or_else(|| CatalogError::Refused("choose a Cloudflare model provider".into()))?;
        let prefix = format!("{}/", provider.as_str());
        let models = snapshot()?
            .get(self.id)
            .and_then(Row::models)
            .ok_or_else(|| {
                CatalogError::Parse("Cloudflare model catalog is unavailable".into(), None)
            })?;
        let mut rows = Vec::new();
        for (id, record) in models {
            if !id.starts_with(&prefix) {
                continue;
            }
            let metadata = parse_model(record)?;
            let Some(context) = metadata["limit"]["context"].as_u64().filter(|n| *n > 0) else {
                continue;
            };
            if metadata["tool_call"] == true
                && metadata["modalities"]["output"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item == "text"))
            {
                rows.push(serde_json::json!({"id":id,"max_model_len":context}));
            }
        }
        if rows.is_empty() {
            return Err(CatalogError::Refused(
                "the selected Cloudflare provider has no supported text model".into(),
            ));
        }
        let listing = serde_json::to_vec(&serde_json::json!({"data":rows})).map_err(|error| {
            CatalogError::Encode(
                "Cloudflare model list cannot be encoded".into(),
                Arc::new(error),
            )
        })?;
        validate_listing(&listing)?;
        Ok(listing)
    }
}

pub fn metadata() -> Result<Value, CatalogError> {
    match snapshot()?.get("cloudflare-ai-gateway") {
        Some(gateway) => gateway.materialize(),
        None => Ok(Value::Null),
    }
}
