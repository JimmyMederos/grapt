//! Provider metadata shared by every connection surface.
//! Bundled model catalog seeding.
// Copyright 2025 OpenAI. See licenses/openai-codex/.
// Public metadata: models.dev, MIT; see licenses/models-dev/.
#[cfg(test)]
mod bundled_tests;
mod compatible {
    //! Explicit compatible replay contracts, independent of endpoint addresses.
    use grapt_types::ProviderId;
    use serde_json::Value;

    /// Whether earlier reasoning goes back as `reasoning_content` on assistant
    /// messages. Local server presets render it into the chat template; a catalog
    /// model declares it with `interleaved.field`. Arbitrary `custom` endpoints do
    /// not opt in automatically. Only reasoning the same model returned is ever
    /// replayed, so a model that streams none receives no extra field.
    pub fn replays_reasoning_content(provider: &ProviderId, model: Option<&Value>) -> bool {
        let id = provider.as_str();
        id == "deepseek"
            || super::endpoint_provider(id).is_some_and(|row| row.local.is_some())
            || model.is_some_and(|record| {
                record["interleaved"]["field"].as_str() == Some("reasoning_content")
            })
    }

    /// A local model server preset or a custom endpoint: the user runs the server
    /// and it bounds output by the context it has left.
    pub fn self_hosted(provider: &ProviderId) -> bool {
        let id = provider.as_str();
        id == "custom" || super::endpoint_provider(id).is_some_and(|row| row.local.is_some())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use serde_json::json;

        type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

        fn replays(provider: &str, model: Option<Value>) -> TestResult<bool> {
            Ok(replays_reasoning_content(
                &ProviderId::new(provider).ok_or("empty provider id")?,
                model.as_ref(),
            ))
        }

        #[test]
        fn local_servers_and_declared_models_replay_reasoning() -> TestResult {
            for provider in ["deepseek", "vllm", "lmstudio", "llamacpp", "ollama"] {
                assert!(replays(provider, None)?, "{provider}");
            }
            assert!(!replays("custom", None)?);
            let declared = json!({"interleaved":{"field":"reasoning_content"}});
            assert!(replays("togetherai", Some(declared))?);
            assert!(!replays("togetherai", Some(json!({"interleaved":true})))?);
            assert!(!replays(
                "openrouter",
                Some(json!({"interleaved":{"field":"reasoning_details"}}))
            )?);
            assert!(!replays("infomaniak", None)?);
            assert!(!replays("groq", Some(json!({})))?);
            Ok(())
        }
    }
}
mod decode;
mod endpoint;
mod error;
mod listing;
#[cfg(test)]
mod listing_tests;
pub mod pricing;
pub mod refresh;
mod supplement;
pub use compatible::{replays_reasoning_content, self_hosted};
pub use endpoint::{endpoint_provider, EndpointProvider};
pub use error::CatalogError;
pub use supplement::{absent_from as supplement_absent_from, merge_into as merge_supplement};

use crate::store::Family;
use decode::Field;
use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::{value::RawValue, Map, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
pub mod cloudflare;

/// The bundled public catalog, gzip-compressed by the build script.
const BUNDLED_GZIP: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/models.dev.json.gz"));
const MAX_BUNDLED_BYTES: u64 = 16 * 1024 * 1024;

/// The bundled public catalog's exact JSON bytes, decompressed on demand so
/// the image carries only the compressed form. Profile seeding needs the
/// original bytes, without the supplement or any reserialization.
pub fn bundled() -> Result<Vec<u8>, CatalogError> {
    use std::io::Read;
    let mut bytes = Vec::new();
    flate2::read::GzDecoder::new(BUNDLED_GZIP)
        .take(MAX_BUNDLED_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            CatalogError::Io(
                format!("bundled model catalog cannot be decompressed: {error}"),
                Arc::new(error),
            )
        })?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_BUNDLED_BYTES {
        return Err(CatalogError::Refused(
            "bundled model catalog exceeds its byte bound".into(),
        ));
    }
    Ok(bytes)
}

// Provider fields supply KeyProvider's static strings. Only object-valued
// model maps are split off for lazy lookup and supplement insertion.
struct Provider<'a> {
    metadata: Map<String, Value>,
    models: Option<Models<'a>>,
}

impl<'de> Deserialize<'de> for Provider<'de> {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        struct ProviderVisitor;

        impl<'de> Visitor<'de> for ProviderVisitor {
            type Value = Provider<'de>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a provider object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut metadata = Map::new();
                let mut last_models = None;
                while let Some(key) = map.next_key::<String>()? {
                    if key == "models" {
                        last_models = Some(map.next_value::<Field<Models>>()?);
                    } else {
                        metadata.insert(key, map.next_value()?);
                    }
                }
                let models = match last_models {
                    Some(Field::Object(models)) => Some(models),
                    Some(Field::Other(value)) => {
                        metadata.insert("models".into(), value);
                        None
                    }
                    None => None,
                };
                Ok(Provider { metadata, models })
            }
        }
        input.deserialize_map(ProviderVisitor)
    }
}

type Row<'a> = Field<Provider<'a>>;

impl<'a> Row<'a> {
    fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Field::Object(row) => row.metadata.get(key),
            Field::Other(_) => None,
        }
    }

    fn models(&self) -> Option<&Models<'a>> {
        match self {
            Field::Object(row) => row.models.as_ref(),
            Field::Other(_) => None,
        }
    }

    fn materialize(&self) -> Result<Value, CatalogError> {
        let provider = match self {
            Field::Object(row) => row,
            Field::Other(value) => return Ok(value.clone()),
        };
        let mut row = provider.metadata.clone();
        if let Some(records) = &provider.models {
            let mut models = Map::new();
            for (id, record) in records {
                models.insert(id.clone(), parse_model(record)?);
            }
            row.insert("models".into(), Value::Object(models));
        }
        Ok(Value::Object(row))
    }
}

type Models<'a> = BTreeMap<String, &'a RawValue>;
type Snapshot<'a> = BTreeMap<String, Row<'a>>;

/// A profile uses the same strict decoder as the bundled index, but has its
/// own shape diagnostics and does not implicitly include the supplement.
/// Leave non-object roots and malformed rows intact for the caller.
#[derive(Debug)]
pub struct ProfileCatalog<'a> {
    pub providers: Value,
    pub models: BTreeMap<String, BTreeMap<String, &'a RawValue>>,
}

impl From<Value> for ProfileCatalog<'_> {
    fn from(providers: Value) -> Self {
        Self {
            providers,
            models: BTreeMap::new(),
        }
    }
}

impl<'a> ProfileCatalog<'a> {
    pub fn parse(bytes: &'a [u8]) -> serde_json::Result<Self> {
        decode::validate(bytes)?;
        let mut models = BTreeMap::new();
        let providers = match serde_json::from_slice::<Field<Snapshot>>(bytes)? {
            Field::Other(value) => value,
            Field::Object(rows) => {
                let mut providers = Map::new();
                for (id, row) in rows {
                    let value = match row {
                        Field::Other(value) => value,
                        Field::Object(mut row) => {
                            if let Some(records) = row.models {
                                models.insert(id.clone(), records);
                                // An empty object reserves space for additions and
                                // distinguishes a valid map from a missing one.
                                row.metadata
                                    .insert("models".into(), Value::Object(Map::new()));
                            }
                            Value::Object(row.metadata)
                        }
                    };
                    providers.insert(id, value);
                }
                Value::Object(providers)
            }
        };
        Ok(Self { providers, models })
    }
}

fn snapshot() -> Result<&'static Snapshot<'static>, CatalogError> {
    static SNAPSHOT: OnceLock<Result<Snapshot<'static>, CatalogError>> = OnceLock::new();
    SNAPSHOT
        .get_or_init(build_snapshot)
        .as_ref()
        .map_err(Clone::clone)
}

fn invalid_catalog(error: serde_json::Error) -> CatalogError {
    if error.is_data() {
        return CatalogError::Parse("bundled provider catalog is invalid".into(), None);
    }
    CatalogError::Parse(
        "bundled model catalog is invalid".into(),
        Some(Arc::new(error)),
    )
}

fn parse_model(record: &RawValue) -> Result<Value, CatalogError> {
    serde_json::from_str(record.get()).map_err(invalid_catalog)
}

fn models(provider: &str) -> Result<&'static Models<'static>, CatalogError> {
    // Custom and local endpoints need not have a catalog entry.
    static EMPTY: Models = BTreeMap::new();
    Ok(snapshot()?
        .get(provider)
        .and_then(Row::models)
        .unwrap_or(&EMPTY))
}

fn bundled_model(models: &Models, id: &str) -> Result<Value, CatalogError> {
    match models.get(id) {
        Some(record) => parse_model(record),
        None => Ok(Value::Null),
    }
}

fn build_snapshot() -> Result<Snapshot<'static>, CatalogError> {
    static BYTES: OnceLock<Result<Vec<u8>, CatalogError>> = OnceLock::new();
    let bytes = BYTES.get_or_init(bundled).as_ref().map_err(Clone::clone)?;
    index_snapshot(bytes)
}

fn index_snapshot(bytes: &[u8]) -> Result<Snapshot<'_>, CatalogError> {
    decode::validate(bytes).map_err(invalid_catalog)?;
    let mut providers: Snapshot = serde_json::from_slice(bytes).map_err(invalid_catalog)?;
    for (id, supplement) in supplement::indexed()? {
        let (Some(Field::Object(base)), Field::Object(extra)) =
            (providers.get_mut(&id), supplement)
        else {
            continue;
        };
        if let (Some(existing), Some(records)) = (&mut base.models, extra.models) {
            for (id, model) in records {
                existing.entry(id).or_insert(model);
            }
        }
    }
    if providers.len() > 256
        || providers
            .values()
            .filter_map(Row::models)
            .map(BTreeMap::len)
            .sum::<usize>()
            > 16384
    {
        return Err(CatalogError::Refused(
            "bundled model catalog exceeds its row bound".into(),
        ));
    }
    Ok(providers)
}

#[derive(Debug)]
pub struct CatalogIntegration {
    pub id: &'static str,
    pub name: &'static str,
    pub key: Option<KeyProvider>,
}

pub fn integrations() -> Result<Vec<CatalogIntegration>, CatalogError> {
    let providers = snapshot()?;
    let mut rows: Vec<_> = providers
        .iter()
        .map(|(id, row)| {
            if row.get("id").and_then(Value::as_str) != Some(id.as_str())
                || id.is_empty()
                || id.len() > 64
            {
                return Err(CatalogError::Refused(
                    "bundled provider identity is invalid".into(),
                ));
            }
            let name = row
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| CatalogError::Refused("bundled provider name is missing".into()))?;
            Ok(CatalogIntegration {
                id,
                name,
                key: KeyProvider::from_row(id, row),
            })
        })
        .collect::<Result<_, CatalogError>>()?;
    for row in endpoint::local_servers() {
        if providers.contains_key(row.id) {
            continue;
        }
        let local = KeyProvider::local(row)
            .ok_or_else(|| CatalogError::Refused("local server preset is invalid".into()))?;
        rows.push(CatalogIntegration {
            id: local.id,
            name: local.name,
            key: Some(local),
        });
    }
    let custom = KeyProvider::custom();
    rows.push(CatalogIntegration {
        id: custom.id,
        name: custom.name,
        key: Some(custom),
    });
    Ok(rows)
}

/// A provider whose default SDK path has an implemented request and key shape.
#[derive(Debug, Clone, Copy)]
pub struct KeyProvider {
    id: &'static str,
    name: &'static str,
    base: &'static str,
    sdk: &'static str,
    family: Family,
    cloudflare: Option<grapt_types::cloudflare::CloudflareProviderId>,
}

impl KeyProvider {
    fn custom() -> Self {
        Self {
            id: "custom",
            cloudflare: None,
            name: "Custom / local provider",
            base: "",
            sdk: "@ai-sdk/openai-compatible",
            family: Family::OpenaiCompatible,
        }
    }

    /// A local model server the bundled catalogue does not name: the same
    /// compatible chat wire as a custom endpoint, under the server's own name.
    fn local(row: &'static EndpointProvider) -> Option<Self> {
        Some(Self {
            id: row.id,
            name: row.local?.name,
            ..Self::custom()
        })
    }

    pub fn from_id(id: &str) -> Result<Option<Self>, CatalogError> {
        if id == "custom" {
            return Ok(Some(Self::custom()));
        }
        let Some((id, row)) = snapshot()?.get_key_value(id) else {
            return Ok(endpoint_provider(id).and_then(Self::local));
        };
        Ok(Self::from_row(id, row))
    }

    fn from_row(id: &'static str, row: &'static Row<'_>) -> Option<Self> {
        if id == "amazon-bedrock" {
            return Some(Self {
                id,
                name: "Amazon Bedrock",
                base: "https://bedrock-runtime.us-east-1.amazonaws.com",
                sdk: "@ai-sdk/amazon-bedrock",
                cloudflare: None,
                family: Family::BedrockConverse,
            });
        }
        if matches!(id, "azure" | "azure-cognitive-services") {
            return Some(Self {
                id,
                name: row.get("name")?.as_str()?,
                base: "",
                sdk: "@ai-sdk/azure",
                cloudflare: None,
                family: Family::OpenaiResponses,
            });
        }
        if id == "cloudflare-ai-gateway" {
            return Some(Self {
                id,
                name: row.get("name")?.as_str()?,
                base: "https://gateway.ai.cloudflare.com",
                sdk: "ai-gateway-provider",
                family: Family::OpenaiResponses,
                cloudflare: None,
            });
        }
        // These IDs need a token exchange or cloud signing even when the
        // catalog describes their final wire format as OpenAI-compatible.
        if matches!(
            id,
            "github-copilot"
                | "github-copilot-enterprise"
                | "amazon-bedrock"
                | "amazon-bedrock-mantle"
        ) {
            return None;
        }
        if id == "watsonx" {
            return Some(Self {
                id,
                name: row.get("name")?.as_str()?,
                base: "",
                cloudflare: None,
                sdk: "watsonx-ai-provider",
                family: Family::WatsonxChat,
            });
        }
        if matches!(id, "google-vertex" | "google-vertex-anthropic") {
            return Some(Self {
                id,
                name: row.get("name")?.as_str()?,
                base: "",
                cloudflare: None,
                sdk: row.get("npm")?.as_str()?,
                family: if id == "google-vertex-anthropic" {
                    Family::VertexAnthropic
                } else {
                    Family::VertexGemini
                },
            });
        }
        Self::compatible_catalog_entry(id, row)
    }

    fn compatible_catalog_entry(id: &'static str, row: &'static Row<'_>) -> Option<Self> {
        let sdk = row.get("npm")?.as_str()?;
        let compatible_base = match (id, sdk) {
            ("mistral", "@ai-sdk/mistral") => Some("https://api.mistral.ai/v1"),
            ("xai", "@ai-sdk/xai") => Some("https://api.x.ai/v1"),
            ("cerebras", "@ai-sdk/cerebras") => Some("https://api.cerebras.ai/v1"),
            ("groq", "@ai-sdk/groq") => Some("https://api.groq.com/openai/v1"),
            ("deepinfra", "@ai-sdk/deepinfra") => Some("https://api.deepinfra.com/v1/openai"),
            ("togetherai", "@ai-sdk/togetherai") => Some("https://api.together.xyz/v1"),
            ("merge-gateway", "merge-gateway-ai-sdk-provider") => {
                Some("https://api-gateway.merge.dev/v1/ai-sdk")
            }
            ("salad-cloud", "@saladtechnologies-oss/ai-sdk-provider") => {
                Some("https://ai.salad.cloud/v1")
            }
            _ => None,
        };
        let family = match sdk {
            "@ai-sdk/cohere" if id == "cohere" => Family::CohereChat,
            "@ai-sdk/openai" => Family::OpenaiResponses,
            "@ai-sdk/google" if id == "google" => Family::GoogleGemini,
            "@ai-sdk/anthropic" => Family::AnthropicMessages,
            "@ai-sdk/openai-compatible" | "@openrouter/ai-sdk-provider" => Family::OpenaiCompatible,
            _ if compatible_base.is_some() => Family::OpenaiCompatible,
            _ => return None,
        };
        if row.get("env")?.as_array()?.is_empty() {
            return None;
        }
        let explicit_workspace = (id == "databricks" || endpoint_provider(id).is_some())
            && sdk == "@ai-sdk/openai-compatible";
        let base = match id {
            "cohere" => "https://api.cohere.com",
            _ if explicit_workspace => "",
            "openai" => "https://api.openai.com/v1",
            "google" => "https://generativelanguage.googleapis.com/v1beta",
            "anthropic" => "https://api.anthropic.com/v1",
            _ => compatible_base.or_else(|| row.get("api")?.as_str())?,
        };
        if !explicit_workspace
            && (base.contains(['{', '}', '$'])
                || grapt_login::vault::ApiDestination::parse(base).is_err())
        {
            return None;
        }
        Some(Self {
            id,
            name: row.get("name")?.as_str()?,
            base,
            sdk,
            family,
            cloudflare: None,
        })
    }

    pub fn id(self) -> &'static str {
        self.id
    }
    pub fn name(self) -> &'static str {
        self.name
    }
    pub fn environment_names(self) -> Result<Vec<&'static str>, CatalogError> {
        // Workspace coordinates come from typed setup, never an exported secret.
        if matches!(self.id, "custom" | "databricks")
            || endpoint_provider(self.id).is_some()
            || self.id == "cloudflare-ai-gateway"
            || self.is_azure()
            || self.family == Family::BedrockConverse
            || self.family.is_vertex()
            || self.family == Family::WatsonxChat
        {
            return Ok(Vec::new());
        }
        let names = snapshot()?
            .get(self.id)
            .and_then(|provider| provider.get("env")?.as_array())
            .filter(|names| names.len() <= 16)
            .ok_or_else(|| {
                CatalogError::Refused("provider environment names exceed their bound".into())
            })?;
        let names = names
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .filter(|name| {
                        !name.is_empty()
                            && name.len() <= 128
                            && name
                                .bytes()
                                .all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
                    })
                    .ok_or_else(|| {
                        CatalogError::Refused("provider environment name is invalid".to_owned())
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        // Only a credential is read from the environment; an account, host or
        // address variable beside it is not a key.
        Ok(names
            .into_iter()
            .filter(|name| credential_name(name))
            .collect())
    }
    pub fn allows_environment(self, name: &str) -> Result<bool, CatalogError> {
        Ok(self.environment_names()?.contains(&name))
    }
    pub fn api_base(self) -> &'static str {
        self.base
    }
    pub fn family(self) -> Family {
        self.family
    }

    pub fn permits_empty_local_key(self) -> bool {
        self.id == "custom"
            || endpoint_provider(self.id).is_some_and(|row| row.permits_empty_local_key)
    }

    /// A custom endpoint on the wire its user chose: Chat Completions,
    /// Responses, or Messages keyed by `x-api-key`. Other providers keep the
    /// wire their catalogue row names.
    pub fn with_custom_wire(mut self, family: Family) -> Result<Self, CatalogError> {
        if self.id != "custom" {
            return Err(CatalogError::Refused(
                "only a custom endpoint chooses its protocol".into(),
            ));
        }
        if !matches!(
            family,
            Family::OpenaiCompatible | Family::OpenaiResponses | Family::AnthropicMessages
        ) {
            return Err(CatalogError::Refused(
                "a custom endpoint speaks chat, responses or anthropic".into(),
            ));
        }
        self.family = family;
        Ok(self)
    }

    pub fn for_model(mut self, model: &str) -> Self {
        if self.messages_model(model) {
            self.family = Family::AnthropicMessages;
        }
        self
    }

    /// Whether a mixed endpoint serves `model` on its Messages wire.
    fn messages_model(self, model: &str) -> bool {
        endpoint_provider(self.id)
            .and_then(|row| row.messages_model_prefix)
            .is_some_and(|prefix| model.starts_with(prefix))
    }

    pub fn placement(self) -> grapt_login::key::KeyPlacement {
        if self.family == Family::GoogleGemini {
            grapt_login::key::KeyPlacement::Google
        } else if self.family == Family::CohereChat {
            grapt_login::key::KeyPlacement::Cohere
        } else if self.family == Family::AnthropicMessages && endpoint_provider(self.id).is_none() {
            grapt_login::key::KeyPlacement::Anthropic
        } else {
            grapt_login::key::KeyPlacement::Bearer
        }
    }
    pub fn route(self) -> &'static str {
        match self.family {
            Family::CohereChat => "cohere-chat",
            Family::BedrockConverse => "converse-stream",
            Family::AnthropicMessages | Family::VertexAnthropic => "messages",
            Family::GoogleGemini | Family::VertexGemini => "generate-content",
            Family::OpenaiResponses => "responses",
            Family::OpenaiCompatible | Family::WatsonxChat => "chat-completions",
            Family::ChatgptCodex => "responses",
        }
    }

    pub fn is_azure(self) -> bool {
        matches!(self.id, "azure" | "azure-cognitive-services")
    }
}

/// Whether an environment variable's name says it holds a credential.
fn credential_name(name: &str) -> bool {
    ["KEY", "TOKEN", "PAT", "SECRET"]
        .iter()
        .any(|end| name.ends_with(end))
}

// Separate the rows from their envelope so filtering can reuse them and
// preserve every other field. Validate all identities before selecting any row.
fn validate_listing(bytes: &[u8]) -> Result<(Value, Vec<Value>), CatalogError> {
    if bytes.len() > 4 * 1024 * 1024 {
        return Err(CatalogError::Refused(
            "provider model list exceeds its byte bound".into(),
        ));
    }
    let mut listing: Value = serde_json::from_slice(bytes).map_err(|error| {
        CatalogError::Parse(
            "provider model list is invalid".into(),
            Some(Arc::new(error)),
        )
    })?;
    let Some(Value::Array(rows)) = listing.get_mut("data").map(Value::take) else {
        return Err(CatalogError::Parse(
            "provider model list is invalid".into(),
            None,
        ));
    };
    if rows.len() > 1024
        || rows.iter().any(|row| {
            row["id"]
                .as_str()
                .is_none_or(|id| id.is_empty() || id.len() > 256)
        })
    {
        return Err(CatalogError::Refused(
            "provider model list exceeds its row or identity bound".into(),
        ));
    }
    Ok((listing, rows))
}
