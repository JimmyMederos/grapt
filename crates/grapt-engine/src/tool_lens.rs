//! Pure ToolLens compilation, non-authorizing lineage classification,
//! vocabulary projection, and wire-name collision checks.
//!
//! Kept strictly acyclic inside `grapt-engine`: no store I/O, no runtime
//! execution, and no product-layer tool implementations live here.

use std::collections::BTreeMap;

use grapt_provider::{ProtocolFamily, ToolDefinition};
use grapt_types::tool_lens::{
    HostShell, LensId, LensPin, LensSelection, LensVersion, ModelToolFamily, SchemaDialect,
    WireCaps,
};

const PATCH_TOOL: &str = "patch";
const APPLY_PATCH_TOOL: &str = "apply_patch";
const RETIRED_CANONICAL_TOOLS: &[&str] = &["read_lines", "subagent"];

/// Errors raised while compiling a ToolLens surface or checking external tools.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ToolLensError {
    #[error("external tool '{external}' collides with reserved built-in wire name '{reserved}'")]
    ExternalCollision { external: String, reserved: String },
    #[error("duplicate built-in wire tool name '{name}' in compiled lens")]
    DuplicateWireTool { name: String },
}

/// Non-authorizing model-family classification for ToolLens selection.
///
/// Never infers GPT from `OpenAiCompatible` transport or Muse from arbitrary
/// local endpoints; unclassified models return [`ModelToolFamily::Unknown`],
/// which defaults to `canonical`.
pub fn classify_model_family(
    provider_id: &str,
    model_id: &str,
    family_hint: Option<&str>,
) -> ModelToolFamily {
    let model = strip_provider_prefix(model_id).to_ascii_lowercase();
    let hint = family_hint.map(str::to_ascii_lowercase);
    let check = |s: &str| {
        if s.starts_with("claude") || s.contains("anthropic.claude") {
            Some(ModelToolFamily::Claude)
        } else if s.starts_with("gemini") {
            Some(ModelToolFamily::Gemini)
        } else if s.starts_with("glimmer")
            || s.starts_with("muse-glimmer")
            || s.starts_with("muse-")
            || s == "muse"
        {
            Some(ModelToolFamily::Muse)
        } else if gpt_generation(s).is_some_and(|major| major >= 5)
            || s.starts_with("codex")
            || s.starts_with("o3")
            || s.starts_with("o4")
        {
            Some(ModelToolFamily::GptCodex)
        } else {
            None
        }
    };
    if let Some(found) = check(&model) {
        return found;
    }
    if let Some(hint) = hint.as_deref().and_then(check) {
        return hint;
    }
    // Provider IDs alone are only decisive for single-lineage first-party providers.
    match provider_id.to_ascii_lowercase().as_str() {
        "anthropic" | "google-vertex-anthropic" => ModelToolFamily::Claude,
        _ => ModelToolFamily::Unknown,
    }
}

/// The major version a GPT model id names, such as 6 for `gpt-6.3-astra`.
fn gpt_generation(model: &str) -> Option<u32> {
    let version = model.strip_prefix("gpt-")?;
    let end = version
        .find(|next: char| !next.is_ascii_digit())
        .unwrap_or(version.len());
    version.get(..end)?.parse().ok()
}

fn strip_provider_prefix(model_id: &str) -> &str {
    model_id.rsplit_once('/').map_or(model_id, |(_, tail)| tail)
}

/// Derive protocol-level wire capabilities for lens compilation.
pub fn wire_capabilities(
    family: ProtocolFamily,
    supports_image_input: bool,
    supports_native_web_search: bool,
    sandbox_active: bool,
    ephemeral: bool,
    interactive: bool,
) -> WireCaps {
    let freeform_text_tools = matches!(
        family,
        ProtocolFamily::OpenAiResponses | ProtocolFamily::ChatGptCodex
    );
    let schema_dialect = match family {
        ProtocolFamily::OpenAiResponses | ProtocolFamily::ChatGptCodex => {
            SchemaDialect::OpenAiStrict
        }
        ProtocolFamily::GoogleGemini | ProtocolFamily::VertexGemini => SchemaDialect::GeminiOpenApi,
        ProtocolFamily::OpenAiCompatible | ProtocolFamily::WatsonxChat => SchemaDialect::FlatClosed,
        ProtocolFamily::AnthropicMessages
        | ProtocolFamily::VertexAnthropic
        | ProtocolFamily::BedrockConverse
        | ProtocolFamily::CohereChat => SchemaDialect::JsonSchema,
    };
    WireCaps {
        freeform_text_tools,
        schema_dialect,
        supports_image_input,
        supports_native_web_search,
        supports_defer_loading: false,
        sandbox_active,
        ephemeral,
        interactive,
    }
}

/// Resolve the active [`LensPin`] for a new cache epoch.
///
/// In PR 0, only `canonical@1` (legacy) and `canonical@2` (current) are
/// executable profiles, guaranteeing zero behavioral change until subsequent
/// PRs add and benchmark differentiated lenses.
pub const fn resolve_pin(
    _selection: LensSelection,
    _family: ModelToolFamily,
    host: HostShell,
    retire_legacy: bool,
) -> LensPin {
    if retire_legacy {
        LensPin::canonical_current(host)
    } else {
        LensPin::canonical_legacy(host)
    }
}

/// Pure bidirectional mapping between canonical tool names and active wire
/// tool names, plus case-insensitive collision reservation for external tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LensVocabulary {
    canonical_to_wire: BTreeMap<String, String>,
    wire_to_canonical: BTreeMap<String, String>,
    reserved_lower: BTreeMap<String, String>,
}

impl LensVocabulary {
    /// Identity vocabulary for `canonical@1` / `canonical@2`.
    pub fn canonical() -> Self {
        Self {
            canonical_to_wire: BTreeMap::new(),
            wire_to_canonical: BTreeMap::new(),
            reserved_lower: BTreeMap::new(),
        }
    }

    /// Build a vocabulary from `(canonical, wire)` pairs plus all canonical
    /// built-in names that remain reserved against external shadowing.
    pub fn from_pairs<I, C, W>(pairs: I) -> Result<Self, ToolLensError>
    where
        I: IntoIterator<Item = (C, W)>,
        C: Into<String>,
        W: Into<String>,
    {
        let mut canonical_to_wire = BTreeMap::new();
        let mut wire_to_canonical = BTreeMap::new();
        let mut reserved_lower = BTreeMap::new();
        for (canonical, wire) in pairs {
            let canonical = canonical.into();
            let wire = wire.into();
            let wire_lower = wire.to_ascii_lowercase();
            let canonical_lower = canonical.to_ascii_lowercase();
            if reserved_lower.contains_key(&wire_lower) {
                return Err(ToolLensError::DuplicateWireTool { name: wire });
            }
            if canonical_lower != wire_lower && reserved_lower.contains_key(&canonical_lower) {
                return Err(ToolLensError::DuplicateWireTool { name: canonical });
            }
            reserved_lower.insert(wire_lower.clone(), wire.clone());
            if canonical_lower != wire_lower {
                reserved_lower.insert(canonical_lower, canonical.clone());
            }
            canonical_to_wire.insert(canonical.clone(), wire.clone());
            wire_to_canonical.insert(wire, canonical);
        }
        Ok(Self {
            canonical_to_wire,
            wire_to_canonical,
            reserved_lower,
        })
    }

    /// Model-facing wire name for `canonical`, falling back to `canonical`.
    pub fn name_for<'a>(&'a self, canonical: &'a str) -> &'a str {
        self.canonical_to_wire
            .get(canonical)
            .map_or(canonical, String::as_str)
    }

    /// Canonical built-in name for a model-facing wire name, if mapped.
    pub fn canonical_for(&self, wire: &str) -> Option<&str> {
        self.wire_to_canonical.get(wire).map(String::as_str)
    }

    /// Check whether `name` collides case-insensitively with any reserved
    /// built-in wire or canonical tool name.
    pub fn collision_for(&self, name: &str) -> Option<&str> {
        self.reserved_lower
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    /// True when at least one canonical tool is projected under a different
    /// wire name (false for `canonical@1` and `canonical@2`).
    pub fn has_projected_renames(&self) -> bool {
        self.canonical_to_wire
            .iter()
            .any(|(canonical, wire)| canonical != wire)
    }

    /// Reject any external tool (MCP or plugin) whose name collides
    /// case-insensitively with a reserved wire or canonical tool name.
    pub fn validate_external_names(
        &self,
        external: &[ToolDefinition],
    ) -> Result<(), ToolLensError> {
        for tool in external {
            if let Some(reserved) = self.collision_for(&tool.name) {
                return Err(ToolLensError::ExternalCollision {
                    external: tool.name.clone(),
                    reserved: reserved.to_owned(),
                });
            }
        }
        Ok(())
    }
}

/// A compiled, immutable ToolLens surface for one physical attempt.
#[derive(Debug, Clone)]
pub struct CompiledLens {
    pin: LensPin,
    vocabulary: LensVocabulary,
    definitions: Vec<ToolDefinition>,
}

impl CompiledLens {
    /// Compile the canonical control lens (`canonical@1` legacy or
    /// `canonical@2` current), reproducing `selection.rs` byte-for-byte.
    pub fn compile_canonical(
        version: LensVersion,
        host: HostShell,
        caps: &WireCaps,
        mut definitions: Vec<ToolDefinition>,
    ) -> Result<Self, ToolLensError> {
        let withheld = if caps.freeform_text_tools {
            PATCH_TOOL
        } else {
            APPLY_PATCH_TOOL
        };
        let retire_legacy = version.value() >= LensVersion::V2.value();
        definitions.retain(|tool| {
            tool.name != withheld
                && (!retire_legacy || !RETIRED_CANONICAL_TOOLS.contains(&tool.name.as_str()))
        });
        let pairs: Vec<(String, String)> = definitions
            .iter()
            .map(|tool| (tool.name.clone(), tool.name.clone()))
            .collect();
        let vocabulary = LensVocabulary::from_pairs(pairs)?;
        Ok(Self {
            pin: LensPin::new(LensId::Canonical, version, host),
            vocabulary,
            definitions,
        })
    }

    pub const fn pin(&self) -> LensPin {
        self.pin
    }

    pub fn vocabulary(&self) -> &LensVocabulary {
        &self.vocabulary
    }

    pub fn definitions(&self) -> &[ToolDefinition] {
        &self.definitions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_provider::ToolInputFormat;

    fn def(name: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.to_owned(),
            description: Some(format!("{name} tool")),
            input_schema: r#"{"type":"object","properties":{}}"#.to_owned(),
            input_format: ToolInputFormat::Json,
        }
    }

    #[test]
    fn model_family_classification_is_transport_independent_and_conservative() {
        assert_eq!(
            classify_model_family("openrouter", "anthropic/claude-opus-5-5", None),
            ModelToolFamily::Claude
        );
        assert_eq!(
            classify_model_family("bedrock", "anthropic.claude-sonnet-4-5-v1", None),
            ModelToolFamily::Claude
        );
        assert_eq!(
            classify_model_family("openai-compatible", "openai/gpt-5-codex", None),
            ModelToolFamily::GptCodex
        );
        for (model, family) in [
            ("gpt-7.1-nova", ModelToolFamily::GptCodex),
            ("gpt-10", ModelToolFamily::GptCodex),
            ("gpt-4.1", ModelToolFamily::Unknown),
            ("gpt-oss-120b", ModelToolFamily::Unknown),
        ] {
            assert_eq!(classify_model_family("openai", model, None), family);
        }
        assert_eq!(
            classify_model_family("google-vertex", "gemini-3-pro", None),
            ModelToolFamily::Gemini
        );
        assert_eq!(
            classify_model_family("openrouter", "google/gemini-3-pro", None),
            ModelToolFamily::Gemini
        );
        assert_eq!(
            classify_model_family("google-vertex", "gemma-3-27b-it", None),
            ModelToolFamily::Unknown
        );
        assert_eq!(
            classify_model_family("google-vertex", "meta/llama-3.3-70b", None),
            ModelToolFamily::Unknown
        );
        assert_eq!(
            classify_model_family("vllm", "muse-glimmer-1.5-30b", None),
            ModelToolFamily::Muse
        );
        assert_eq!(
            classify_model_family("custom", "local-model", Some("glimmer-1.5")),
            ModelToolFamily::Muse
        );
        // Never infer GPT from OpenAiCompatible or Muse from an arbitrary local model.
        assert_eq!(
            classify_model_family("openai-compatible", "qwen3-coder-32b", None),
            ModelToolFamily::Unknown
        );
        assert_eq!(
            classify_model_family("vllm", "my-custom-finetune", None),
            ModelToolFamily::Unknown
        );
    }

    #[test]
    fn canonical_lens_reproduces_patch_selection_and_retirements(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let base = vec![
            def("read"),
            def("read_lines"),
            def("subagent"),
            def("edit"),
            def("patch"),
            def("apply_patch"),
        ];
        let openai_caps = wire_capabilities(
            ProtocolFamily::OpenAiResponses,
            true,
            true,
            false,
            false,
            true,
        );
        let current = CompiledLens::compile_canonical(
            LensVersion::V2,
            HostShell::PosixSh,
            &openai_caps,
            base.clone(),
        )?;
        let names: Vec<_> = current
            .definitions()
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert_eq!(names, vec!["read", "edit", "apply_patch"]);
        assert_eq!(current.pin().wire_spelling(), "canonical@2+sh");

        let anthropic_caps = wire_capabilities(
            ProtocolFamily::AnthropicMessages,
            true,
            false,
            false,
            false,
            true,
        );
        let legacy = CompiledLens::compile_canonical(
            LensVersion::V1,
            HostShell::PosixSh,
            &anthropic_caps,
            base,
        )?;
        let legacy_names: Vec<_> = legacy
            .definitions()
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert_eq!(
            legacy_names,
            vec!["read", "read_lines", "subagent", "edit", "patch"]
        );
        assert_eq!(legacy.pin().wire_spelling(), "canonical@1+sh");
        Ok(())
    }

    #[test]
    fn vocabulary_reserves_wire_and_canonical_names_case_insensitively(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let vocab = LensVocabulary::from_pairs([("read", "Read"), ("edit", "Edit")])?;
        assert_eq!(vocab.name_for("read"), "Read");
        assert_eq!(vocab.canonical_for("Edit"), Some("edit"));
        assert_eq!(vocab.collision_for("read"), Some("Read"));
        assert_eq!(vocab.collision_for("READ"), Some("Read"));
        assert_eq!(vocab.collision_for("eDiT"), Some("Edit"));
        assert_eq!(vocab.collision_for("mcp__github__list_issues"), None);
        assert!(vocab.has_projected_renames());
        assert!(!LensVocabulary::canonical().has_projected_renames());

        let caps = wire_capabilities(
            ProtocolFamily::AnthropicMessages,
            true,
            false,
            false,
            false,
            true,
        );
        let compiled = CompiledLens::compile_canonical(
            LensVersion::V2,
            HostShell::PosixSh,
            &caps,
            vec![def("read"), def("edit"), def("patch")],
        )?;
        assert!(compiled
            .vocabulary()
            .validate_external_names(&[def("READ")])
            .is_err());
        assert!(compiled
            .vocabulary()
            .validate_external_names(&[def("mcp_server_read")])
            .is_ok());
        assert!(matches!(
            LensVocabulary::from_pairs([("read", "Read"), ("read_file", "read")]),
            Err(ToolLensError::DuplicateWireTool { .. })
        ));
        assert!(matches!(
            LensVocabulary::from_pairs([("a", "b"), ("b", "c")]),
            Err(ToolLensError::DuplicateWireTool { .. })
        ));
        assert!(matches!(
            LensVocabulary::from_pairs([("b", "c"), ("a", "b")]),
            Err(ToolLensError::DuplicateWireTool { .. })
        ));
        assert!(matches!(
            LensVocabulary::from_pairs([("read", "Read"), ("read", "View")]),
            Err(ToolLensError::DuplicateWireTool { .. })
        ));
        Ok(())
    }
}
