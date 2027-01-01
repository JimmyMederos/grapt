//! Pure ToolLens compilation, non-authorizing lineage classification,
//! vocabulary projection, and wire-name collision checks.
//!
//! Kept strictly acyclic inside `grapt-engine`: no store I/O, no runtime
//! execution, and no product-layer tool implementations live here.

use std::collections::BTreeMap;

use std::sync::atomic::{AtomicU64, Ordering};

use grapt_provider::{ProtocolFamily, ToolDefinition, ToolName};
use grapt_types::tool_lens::{
    HostShell, LensDiagnosticKind, LensId, LensPin, LensSelection, LensVersion, ModelToolFamily,
    SchemaDialect, WireCaps,
};

const READ_TOOL: &str = "read";
const PATCH_TOOL: &str = "patch";
const APPLY_PATCH_TOOL: &str = "apply_patch";
const EDIT_TOOL: &str = "edit";
const WRITE_TOOL: &str = "write";
const GLOB_TOOL: &str = "glob";
const GREP_TOOL: &str = "grep";
const LIST_TOOL: &str = "list";
const SHELL_TOOL: &str = "shell";
const EXEC_COMMAND_TOOL: &str = "exec_command";
const WRITE_STDIN_TOOL: &str = "write_stdin";
const VIEW_IMAGE_TOOL: &str = "view_image";
const SUBAGENT_TOOL: &str = "subagent";
const WEB_FETCH_TOOL: &str = "web_fetch";
const RETIRED_CANONICAL_TOOLS: &[&str] = &["read_lines", "subagent"];
const OPENAI_SHELL_ONLY_POSIX_DROPS: &[&str] = &["read", "glob", "grep", "list"];
const SPAWN_AGENT_TOOL: &str = "spawn_agent";
const ASYNC_SUBAGENT_TOOLS: &[&str] = &[
    SPAWN_AGENT_TOOL,
    "wait_agent",
    "send_message",
    "followup_task",
    "interrupt_agent",
    "list_agents",
];

/// Errors raised while compiling a ToolLens surface or checking external tools.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ToolLensError {
    #[error("external tool '{external}' collides with reserved built-in wire name '{reserved}'")]
    ExternalCollision { external: String, reserved: String },
    #[error("duplicate built-in wire tool name '{name}' in compiled lens")]
    DuplicateWireTool { name: String },
    #[error("tool lens '{id}' is not available on this build")]
    UnavailableLens { id: LensId },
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

/// The major version a GPT model id names, such as 6 for `gpt-6.3-astra`. Some
/// deployments drop the dot from the 3 and 4 lines, as in `gpt-35-turbo`.
fn gpt_generation(model: &str) -> Option<u32> {
    let version = model.strip_prefix("gpt-")?;
    let end = version
        .find(|next: char| !next.is_ascii_digit())
        .unwrap_or(version.len());
    match version.get(..end)?.parse().ok()? {
        dotless @ 30..=49 => Some(dotless / 10),
        major => Some(major),
    }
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
/// `LensSelection::Auto` picks the native lens of each family whose A/B
/// benchmark cleared `canonical@2`; every other family stays on canonical.
/// Explicit selections activate the current version regardless of model.
pub const fn resolve_pin(
    selection: LensSelection,
    family: ModelToolFamily,
    host: HostShell,
    retire_legacy: bool,
) -> LensPin {
    let id = match selection {
        LensSelection::Pinned(id) => id,
        LensSelection::Auto => match family {
            ModelToolFamily::Claude => LensId::Anthropic,
            ModelToolFamily::Gemini => LensId::Google,
            ModelToolFamily::Muse => LensId::Muse,
            // The OpenAI A/B run is still pending, so `openai@1` and
            // `openai-shell@1` stay opt-in through an explicit selection.
            ModelToolFamily::GptCodex | ModelToolFamily::Unknown => LensId::Canonical,
        },
    };
    match id {
        LensId::Canonical if retire_legacy => LensPin::canonical_current(host),
        LensId::Canonical => LensPin::canonical_legacy(host),
        LensId::Google => LensPin::new(id, LensVersion::V2, host),
        LensId::Anthropic | LensId::Muse | LensId::OpenAi | LensId::OpenAiShell => {
            LensPin::new(id, LensVersion::V1, host)
        }
    }
}

/// Only these complete, input-independent codec diagnostics may be public.
pub(crate) mod refusal {
    pub(crate) const WRITE_OBJECT: &str = "write_file requires a JSON object with Path and Content";
    pub(crate) const OVERWRITE: &str = "Overwrite must be a boolean";
    pub(crate) const END_LINE: &str =
        "EndLine must be at least StartLine (default 1) and span at most 2000 lines";
    pub(crate) const WAIT: &str = "WaitMsBeforeAsync must be an integer in 500..600000 ms";
    pub(crate) const ENCODING: &str = "tool input could not be encoded after decoding";
    pub(crate) const START_LINE: &str = "StartLine must be a positive integer";
}

/// Outcome of decoding a direct model call's wire JSON parameters under an
/// active [`LensVocabulary`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireDecodeResult {
    /// No parameter rename applied.
    Unchanged(grapt_runtime::BoundedToolInput),
    /// Wire parameters were decoded to canonical keys.
    Decoded(grapt_runtime::BoundedToolInput),
    /// Both a wire alias and its canonical key were present simultaneously.
    /// The input is returned untouched so callers can refuse without partial repair.
    Ambiguous(grapt_runtime::BoundedToolInput),
    /// Strip the lens-only intent before hooks, retaining the constraint.
    CreateOnly(grapt_runtime::BoundedToolInput),
    Invalid(&'static str),
    /// Re-encoding the decoded JSON exceeded [`grapt_runtime::BoundedToolInput`].
    BoundExceeded(grapt_runtime::BoundedToolInput),
}

/// How a request restricts an otherwise live external tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalRestriction {
    NestedOnly,
    Unavailable,
}

/// Pure bidirectional mapping between canonical tool names/parameters and active
/// wire tool names/parameters, plus case-insensitive collision reservation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LensVocabulary {
    canonical_to_wire: BTreeMap<String, String>,
    wire_to_canonical: BTreeMap<String, String>,
    reserved_lower: BTreeMap<String, String>,
    /// Per canonical tool: `canonical_param -> wire_param`.
    param_canonical_to_wire: BTreeMap<String, BTreeMap<String, String>>,
    /// Per canonical tool: `wire_param -> canonical_param`.
    param_wire_to_canonical: BTreeMap<String, BTreeMap<String, String>>,
    closed: bool,
    /// Published names withheld from direct dispatch. Some may still be
    /// visible in the header on behalf of a different, epoch-pinned owner.
    external_restrictions: std::sync::Arc<BTreeMap<String, ExternalRestriction>>,
}

impl LensVocabulary {
    /// Identity vocabulary for `canonical@1` / `canonical@2`.
    pub fn canonical() -> Self {
        Self {
            canonical_to_wire: BTreeMap::new(),
            wire_to_canonical: BTreeMap::new(),
            reserved_lower: BTreeMap::new(),
            param_canonical_to_wire: BTreeMap::new(),
            param_wire_to_canonical: BTreeMap::new(),
            closed: false,
            external_restrictions: Default::default(),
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
            param_canonical_to_wire: BTreeMap::new(),
            param_wire_to_canonical: BTreeMap::new(),
            closed: false,
            external_restrictions: Default::default(),
        })
    }

    /// Mark whether unadvertised built-in tools are refused by dispatch
    /// (closed vocabulary on differentiated lenses; open on legacy canonical).
    pub fn with_closed(mut self, closed: bool) -> Self {
        self.closed = closed;
        self
    }

    /// Reserve additional canonical built-in names (such as tools dropped by a
    /// reduced lens) case-insensitively so external MCP/plugin tools cannot
    /// hijack retired built-in names on a closed lens.
    pub fn with_reserved_builtins<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for name in names {
            let name = name.into();
            self.reserved_lower
                .entry(name.to_ascii_lowercase())
                .or_insert(name);
        }
        self
    }

    pub fn with_external_restrictions(
        mut self,
        restrictions: BTreeMap<String, ExternalRestriction>,
    ) -> Self {
        self.external_restrictions = restrictions.into();
        self
    }

    pub fn external_unavailable(&self, name: &str, nested: bool) -> bool {
        match self.external_restrictions.get(name) {
            Some(ExternalRestriction::Unavailable) => true,
            Some(ExternalRestriction::NestedOnly) => !nested,
            None => false,
        }
    }

    /// True when this vocabulary enforces closed-vocabulary built-in dispatch.
    pub const fn is_closed(&self) -> bool {
        self.closed
    }

    /// Whether canonical built-in `canonical` is executable under this
    /// vocabulary. Open (`canonical@1`/`canonical@2`) allows all built-ins;
    /// closed lenses execute only explicitly offered capabilities.
    pub fn allows_builtin(&self, canonical: &str) -> bool {
        !self.closed || self.canonical_to_wire.contains_key(canonical)
    }

    /// Whether a provider-emitted wire tool name is explicitly advertised by
    /// this vocabulary.
    pub fn offers_wire(&self, wire: &str) -> bool {
        self.wire_to_canonical.contains_key(wire)
    }

    /// Deterministic `(canonical, wire)` pairs advertised by this vocabulary.
    pub fn offered_wire_names(&self) -> impl Iterator<Item = (&str, &str)> {
        self.canonical_to_wire
            .iter()
            .map(|(canonical, wire)| (canonical.as_str(), wire.as_str()))
    }

    /// Restrict this vocabulary to the exact wire definitions actually sent to
    /// the provider (e.g. after filtering `view_image` on text-only models or
    /// withholding denied tools). Preserves `reserved_lower` and `closed`.
    pub fn retain_offered(&self, definitions: &[ToolDefinition]) -> Self {
        let offered: std::collections::HashSet<&str> =
            definitions.iter().map(|def| def.name.as_str()).collect();
        let canonical_to_wire: BTreeMap<String, String> = self
            .canonical_to_wire
            .iter()
            .filter(|(_, wire)| offered.contains(wire.as_str()))
            .map(|(c, w)| (c.clone(), w.clone()))
            .collect();
        let wire_to_canonical: BTreeMap<String, String> = self
            .wire_to_canonical
            .iter()
            .filter(|(wire, _)| offered.contains(wire.as_str()))
            .map(|(w, c)| (w.clone(), c.clone()))
            .collect();
        let param_canonical_to_wire = self
            .param_canonical_to_wire
            .iter()
            .filter(|(c, _)| canonical_to_wire.contains_key(*c))
            .map(|(c, m)| (c.clone(), m.clone()))
            .collect();
        let param_wire_to_canonical = self
            .param_wire_to_canonical
            .iter()
            .filter(|(c, _)| canonical_to_wire.contains_key(*c))
            .map(|(c, m)| (c.clone(), m.clone()))
            .collect();
        Self {
            canonical_to_wire,
            wire_to_canonical,
            reserved_lower: self.reserved_lower.clone(),
            param_canonical_to_wire,
            param_wire_to_canonical,
            closed: self.closed,
            external_restrictions: self.external_restrictions.clone(),
        }
    }

    /// Register wire parameter renames `(canonical_param, wire_param)` for a
    /// canonical tool so inbound calls decode losslessly and Tier 2 hints name
    /// the wire parameters advertised in the active lens schema.
    fn with_tool_param_renames(mut self, canonical_tool: &str, renames: &[(&str, &str)]) -> Self {
        if !self.canonical_to_wire.contains_key(canonical_tool) {
            return self;
        }
        let c2w = self
            .param_canonical_to_wire
            .entry(canonical_tool.to_owned())
            .or_default();
        let w2c = self
            .param_wire_to_canonical
            .entry(canonical_tool.to_owned())
            .or_default();
        for &(canonical_param, wire_param) in renames {
            c2w.insert(canonical_param.to_owned(), wire_param.to_owned());
            w2c.insert(wire_param.to_owned(), canonical_param.to_owned());
        }
        self
    }

    /// Model-facing wire parameter name for `(canonical_tool, canonical_param)`.
    pub fn wire_param_for<'a>(&'a self, canonical_tool: &str, canonical_param: &'a str) -> &'a str {
        self.param_canonical_to_wire
            .get(canonical_tool)
            .and_then(|map| map.get(canonical_param))
            .map_or(canonical_param, String::as_str)
    }

    /// Look up the declared type before decoding inclusive wire coordinates.
    pub(crate) fn canonical_param_for<'a>(&'a self, tool: &str, wire: &'a str) -> &'a str {
        self.param_wire_to_canonical
            .get(tool)
            .and_then(|names| names.get(wire))
            .map_or(wire, String::as_str)
    }

    /// Translate only the product-authored lead, never a file name that
    /// happens to contain the same words.
    pub fn project_edit_failure(&self, cause: &str) -> Option<String> {
        let rest = cause.strip_prefix("edit old_text ")?;
        let tool = self.name_for(EDIT_TOOL);
        let anchor = self.wire_param_for(EDIT_TOOL, "old_text");
        (tool != EDIT_TOOL || anchor != "old_text").then(|| {
            let mut cause = format!("{tool} {anchor} {rest}");
            if rest.starts_with("occurs ") && cause.ends_with(" or set replace_all=true") {
                cause.truncate(cause.len() - "replace_all=true".len());
                cause.push_str(self.wire_param_for(EDIT_TOOL, "replace_all"));
                cause.push_str("=true");
            }
            cause
        })
    }

    /// Whether `canonical_param` is explicitly registered in this lens's
    /// parameter mapping for `canonical_tool` (e.g. `subagent.agent_type`
    /// injected only on `anthropic@1`, never on `canonical@1`).
    pub fn allows_mapped_canonical_param(
        &self,
        canonical_tool: &str,
        canonical_param: &str,
    ) -> bool {
        self.param_canonical_to_wire
            .get(canonical_tool)
            .is_some_and(|map| map.contains_key(canonical_param))
    }

    /// Canonical parameter keys registered in this lens's parameter mapping
    /// for `canonical_tool`, in deterministic sorted order.
    pub fn mapped_canonical_params(&self, canonical_tool: &str) -> impl Iterator<Item = &str> {
        self.param_canonical_to_wire
            .get(canonical_tool)
            .into_iter()
            .flat_map(|map| map.keys().map(String::as_str))
    }

    /// Decode a direct model call's wire JSON parameters back to canonical
    /// parameter names before canonical `call_repair`, hooks, and `prepare_effect`, distinguishing ambiguity and
    /// size-bound overflow so callers can refuse cleanly without partial repair.
    pub fn decode_wire_input_checked(
        &self,
        canonical_tool: &str,
        input: grapt_runtime::BoundedToolInput,
    ) -> WireDecodeResult {
        let Some(renames) = self.param_wire_to_canonical.get(canonical_tool) else {
            return WireDecodeResult::Unchanged(input);
        };
        if canonical_tool == WRITE_TOOL {
            return self.decode_write_input(input, renames.contains_key("Path"));
        }
        let Ok(serde_json::Value::Object(mut obj)) =
            serde_json::from_slice::<serde_json::Value>(input.as_bytes())
        else {
            return WireDecodeResult::Unchanged(input);
        };
        let mut changed = false;
        let mut inclusive = false;
        for (wire, canonical) in renames.iter().filter(|(wire, canonical)| wire != canonical) {
            if let Some(value) = obj.remove(wire) {
                inclusive |= canonical_tool == READ_TOOL
                    && matches!(wire.as_str(), "EndLine" | "endLine" | "end_line");
                if obj.insert(canonical.clone(), value).is_some() {
                    return WireDecodeResult::Ambiguous(input);
                }
                changed = true;
            }
        }
        if renames.contains_key("StartLine")
            && obj
                .get("offset")
                .is_some_and(|value| !matches!(value.as_u64(), Some(1..)))
        {
            return WireDecodeResult::Invalid(refusal::START_LINE);
        }
        if inclusive {
            let start = obj.get("offset").map_or(Some(1), serde_json::Value::as_u64);
            let end = obj.get("limit").and_then(serde_json::Value::as_u64);
            let Some(limit) = start
                .zip(end)
                .and_then(|(s, e)| grapt_types::tool_lens::arguments::inclusive_limit(s, e))
            else {
                return WireDecodeResult::Invalid(refusal::END_LINE);
            };
            obj.insert("limit".into(), limit.into());
        }
        if renames.contains_key("WaitMsBeforeAsync")
            && obj
                .get("timeout_ms")
                .is_some_and(|v| !v.as_u64().is_some_and(|ms| (500..=600_000).contains(&ms)))
        {
            return WireDecodeResult::Invalid(refusal::WAIT);
        }
        if !changed {
            return WireDecodeResult::Unchanged(input);
        }
        Self::encoded_input(input, serde_json::to_vec(&obj), false)
    }

    /// Rename only the outer keys. Canonical repair needs the exact source
    /// text of object content, even when the lens consumes Overwrite.
    fn decode_write_input(
        &self,
        input: grapt_runtime::BoundedToolInput,
        guarded: bool,
    ) -> WireDecodeResult {
        // RawValue skips some JSON checks. An invalid first occurrence must
        // never disappear behind a later Content or Overwrite in the map.
        let Some(mut raw): Option<BTreeMap<String, &serde_json::value::RawValue>> =
            crate::tool_json::unique_value(input.as_bytes())
        else {
            return if guarded {
                WireDecodeResult::Invalid(refusal::WRITE_OBJECT)
            } else {
                WireDecodeResult::Unchanged(input)
            };
        };
        let mut changed = false;
        let create_only = if guarded {
            match raw.remove("Overwrite").map(|v| v.get()) {
                Some(value @ ("true" | "false")) => {
                    changed = true;
                    value == "false"
                }
                None => true,
                Some(_) => return WireDecodeResult::Invalid(refusal::OVERWRITE),
            }
        } else {
            false
        };
        let mut decoded = BTreeMap::new();
        for (key, value) in &raw {
            let name = self.canonical_param_for(WRITE_TOOL, key);
            changed |= name != key;
            if decoded.insert(name, value).is_some() {
                return WireDecodeResult::Ambiguous(input);
            }
        }
        if !changed {
            return if create_only {
                WireDecodeResult::CreateOnly(input)
            } else {
                WireDecodeResult::Unchanged(input)
            };
        }
        let encoded = serde_json::to_vec(&decoded);
        Self::encoded_input(input, encoded, create_only)
    }

    fn encoded_input(
        input: grapt_runtime::BoundedToolInput,
        encoded: Result<Vec<u8>, serde_json::Error>,
        create_only: bool,
    ) -> WireDecodeResult {
        let Ok(encoded) = encoded else {
            return WireDecodeResult::Invalid(refusal::ENCODING);
        };
        match grapt_runtime::BoundedToolInput::new(encoded) {
            Ok(decoded) if create_only => WireDecodeResult::CreateOnly(decoded),
            Ok(decoded) => WireDecodeResult::Decoded(decoded),
            Err(_) => WireDecodeResult::BoundExceeded(input),
        }
    }

    /// Test convenience wrapper returning the decoded or original payload.
    #[cfg(test)]
    pub fn decode_wire_input(
        &self,
        canonical_tool: &str,
        input: grapt_runtime::BoundedToolInput,
    ) -> grapt_runtime::BoundedToolInput {
        match self.decode_wire_input_checked(canonical_tool, input.clone()) {
            WireDecodeResult::Unchanged(v)
            | WireDecodeResult::CreateOnly(v)
            | WireDecodeResult::Decoded(v)
            | WireDecodeResult::Ambiguous(v)
            | WireDecodeResult::BoundExceeded(v) => v,
            WireDecodeResult::Invalid(_) => input,
        }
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

    /// True when this vocabulary is the unrestricted canonical identity map.
    pub fn is_empty(&self) -> bool {
        self.canonical_to_wire.is_empty() && self.reserved_lower.is_empty() && !self.closed
    }

    /// True when `canonical` is actively advertised in this vocabulary.
    pub fn offers_canonical(&self, canonical: &str) -> bool {
        self.canonical_to_wire.contains_key(canonical)
    }

    /// Clone of the `wire -> canonical` mapping for pre-commit projection.
    pub fn wire_to_canonical_map(&self) -> BTreeMap<String, String> {
        self.wire_to_canonical.clone()
    }
}

/// Active ToolLens context supplied to continuation history replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveReplayLens {
    pub pin: LensPin,
    pub vocabulary: LensVocabulary,
}

/// How a durable historical tool exchange is represented in the active
/// request's wire history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayDisposition {
    /// Same lens pin (or unprojected canonical): replay the stored wire name
    /// and raw argument bytes verbatim for prompt-cache stability.
    Verbatim { wire_tool: ToolName },
    /// Cross-pin model/lens switch where the active lens advertises the same
    /// canonical tool with compatible argument and shell semantics.
    Projected { wire_tool: ToolName },
    /// Cross-pin switch where the origin tool is retired, unadvertised, or
    /// incompatible in wire format/host shell; emit a bounded factual note so
    /// strict `tool_call_id` pairing and schemas are never violated.
    FactualNote {
        origin_lens: LensPin,
        origin_wire: String,
        canonical: String,
    },
}

/// Originating projection metadata read from `session.tool.call.projected.1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginProjection<'a> {
    pub lens: LensPin,
    pub wire_tool: &'a ToolName,
    pub canonical: &'a ToolName,
}

fn is_shell_tool(canonical: &str) -> bool {
    matches!(canonical, "shell" | "exec_command" | "write_stdin")
}

/// Decide how a historical durable tool call replays under `active_lens`.
///
/// External (MCP/plugin) tools not listed in `builtin_tools` keep their wire
/// identity unchanged across lens switches and replay `Verbatim`.
pub fn replay_disposition(
    origin: Option<OriginProjection<'_>>,
    canonical_tool: &ToolName,
    active_lens: Option<&ActiveReplayLens>,
    builtin_tools: &[&str],
) -> ReplayDisposition {
    let fallback_wire = || {
        origin
            .as_ref()
            .map_or_else(|| canonical_tool.clone(), |p| p.wire_tool.clone())
    };
    if !builtin_tools.is_empty() && !builtin_tools.contains(&canonical_tool.as_str()) {
        return ReplayDisposition::Verbatim {
            wire_tool: fallback_wire(),
        };
    }
    let Some(active) = active_lens else {
        return ReplayDisposition::Verbatim {
            wire_tool: fallback_wire(),
        };
    };
    let Some(origin) = origin else {
        // Pre-projection or canonical-originated call.
        if active.pin.id == LensId::Canonical && !active.vocabulary.has_projected_renames() {
            return ReplayDisposition::Verbatim {
                wire_tool: canonical_tool.clone(),
            };
        }
        let origin_pin = LensPin::canonical_current(active.pin.host);
        return cross_pin_disposition(origin_pin, canonical_tool.as_str(), canonical_tool, active);
    };
    if origin.lens == active.pin {
        return ReplayDisposition::Verbatim {
            wire_tool: origin.wire_tool.clone(),
        };
    }
    cross_pin_disposition(
        origin.lens,
        origin.wire_tool.as_str(),
        origin.canonical,
        active,
    )
}

fn cross_pin_disposition(
    origin_lens: LensPin,
    origin_wire: &str,
    canonical: &ToolName,
    active: &ActiveReplayLens,
) -> ReplayDisposition {
    let canonical_str = canonical.as_str();
    let shell_mismatch = is_shell_tool(canonical_str) && origin_lens.host != active.pin.host;
    let same_family_wire_shape = origin_lens.id == active.pin.id
        && origin_lens.version == active.pin.version
        && origin_lens.is_executable_pin()
        && active.vocabulary.offers_canonical(canonical_str)
        && active.vocabulary.name_for(canonical_str) == origin_wire
        && compile::compatible_parameters(origin_lens, canonical_str, &active.vocabulary);
    // Only the shell codec varies by host within a frozen executable
    // version. Wire names alone do not establish argument compatibility.
    if !shell_mismatch && same_family_wire_shape {
        if let Some(wire_tool) = ToolName::new(origin_wire) {
            return ReplayDisposition::Projected { wire_tool };
        }
    }
    ReplayDisposition::FactualNote {
        origin_lens,
        origin_wire: origin_wire.to_owned(),
        canonical: canonical_str.to_owned(),
    }
}

/// Lock-free, zero-network closed-enum diagnostic counters for ToolLens
/// projection, repair, and replay telemetry.
#[derive(Debug, Default)]
pub struct LensDiagnostics {
    counters: [AtomicU64; LensDiagnosticKind::COUNT],
}

impl LensDiagnostics {
    pub fn record(&self, kind: LensDiagnosticKind) {
        self.counters[kind.index()].fetch_add(1, Ordering::Relaxed);
    }

    pub fn count(&self, kind: LensDiagnosticKind) -> u64 {
        self.counters[kind.index()].load(Ordering::Relaxed)
    }
}

mod compile;
pub(crate) use compile::diagnostic_spellings;
pub use compile::{CompiledLens, LensDropPolicy};

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_provider::ToolDefinition;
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
    fn edit_failure_projects_the_current_tool_and_anchor_only() -> Result<(), ToolLensError> {
        let vocabulary = LensVocabulary::from_pairs([("edit", "Replace")])?
            .with_tool_param_renames("edit", &[("old_text", "Target")]);
        let cause = "edit old_text not found in edit old_text file";
        assert_eq!(
            vocabulary.project_edit_failure(cause).as_deref(),
            Some("Replace Target not found in edit old_text file")
        );
        assert_eq!(
            LensVocabulary::canonical().project_edit_failure(cause),
            None
        );
        Ok(())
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
            ("gpt-35-turbo", ModelToolFamily::Unknown),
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
    fn auto_selects_only_benchmarked_families_and_explicit_pins_ignore_the_model() {
        for (provider, model, wire) in [
            ("anthropic", "claude-opus-5-6", "anthropic@1+sh"),
            ("google", "gemini-3-pro", "google@2+sh"),
            ("vllm", "muse-glimmer-1.5-30b", "muse@1+sh"),
            ("openai", "gpt-6.3-astra", "canonical@2+sh"),
            ("openai", "o3", "canonical@2+sh"),
            ("openai", "o1", "canonical@2+sh"),
            ("vllm", "qwen3-coder-32b", "canonical@2+sh"),
        ] {
            let family = classify_model_family(provider, model, None);
            let resolve = |selection| resolve_pin(selection, family, HostShell::PosixSh, true);
            assert_eq!(resolve(LensSelection::Auto).to_string(), wire, "{model}");
            for &id in LensId::ALL {
                assert_eq!(resolve(LensSelection::Pinned(id)).id, id, "{model}");
            }
        }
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
    fn patch_fallback_uses_one_language_on_every_current_wire(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut apply = def("apply_patch");
        apply.input_format = ToolInputFormat::Text {
            grammar: "start: PATCH".into(),
        };
        apply.description = Some("Apply *** Begin Patch ... *** End Patch text.".into());
        apply.input_schema = r#"{"type":"object","additionalProperties":false,"required":["input"],"properties":{"input":{"type":"string","minLength":1}}}"#.into();
        for (id, version) in [
            (LensId::Canonical, LensVersion::V2),
            (LensId::OpenAi, LensVersion::V1),
            (LensId::OpenAiShell, LensVersion::V1),
            (LensId::Anthropic, LensVersion::V1),
            (LensId::Google, LensVersion::V1),
            (LensId::Google, LensVersion::V2),
            (LensId::Muse, LensVersion::V1),
        ] {
            for family in [
                ProtocolFamily::OpenAiResponses,
                ProtocolFamily::OpenAiCompatible,
            ] {
                let caps = wire_capabilities(family, true, false, false, false, true);
                let lens = CompiledLens::compile_with_policy(
                    LensPin::new(id, version, HostShell::PosixSh),
                    &caps,
                    vec![def("patch"), apply.clone()],
                    LensDropPolicy {
                        allow_edit_write: false,
                        ..LensDropPolicy::allow_all()
                    },
                )?;
                assert_eq!(lens_names(&lens), ["apply_patch"]);
                assert!(lens.vocabulary().offers_wire("apply_patch"));
                let patch = &lens.definitions()[0];
                if caps.freeform_text_tools {
                    assert_eq!(patch, &apply);
                } else {
                    assert_eq!(patch.input_format, ToolInputFormat::Json);
                    assert_eq!(patch.input_schema, apply.input_schema);
                    let description = patch.description.as_deref().ok_or("patch guidance")?;
                    assert!(
                        description.contains("input field")
                            && description.contains("*** Begin Patch")
                    );
                    assert!(!description.contains("FREEFORM"));
                }
            }
        }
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

    #[test]
    fn replay_disposition_preserves_same_pin_verbatim_and_projects_or_notes_cross_pin(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let builtins = ["read", "edit", "shell", "apply_patch"];
        let anthropic_v1 = LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::PosixSh);
        let anthropic_v2 = LensPin::new(LensId::Anthropic, LensVersion::V2, HostShell::PosixSh);
        let google_pin = LensPin::new(LensId::Google, LensVersion::V1, HostShell::PosixSh);
        let cmd_pin = LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::WindowsCmd);
        let av =
            LensVocabulary::from_pairs([("read", "Read"), ("edit", "Edit"), ("shell", "Bash")])?;
        let gv = LensVocabulary::from_pairs([
            ("read", "read_file"),
            ("edit", "replace"),
            ("shell", "run_shell_command"),
        ])?;
        let active_a1 = ActiveReplayLens {
            pin: anthropic_v1,
            vocabulary: av.clone(),
        };
        let active_a2 = ActiveReplayLens {
            pin: anthropic_v2,
            vocabulary: av.clone(),
        };
        let active_g = ActiveReplayLens {
            pin: google_pin,
            vocabulary: gv,
        };
        let active_cmd = ActiveReplayLens {
            pin: cmd_pin,
            vocabulary: av,
        };
        let (w_edit, c_edit) = (
            ToolName::new("Edit").ok_or("Edit")?,
            ToolName::new("edit").ok_or("edit")?,
        );
        let (w_bash, c_shell) = (
            ToolName::new("Bash").ok_or("Bash")?,
            ToolName::new("shell").ok_or("shell")?,
        );
        let mcp = ToolName::new("mcp_github__list_issues").ok_or("mcp")?;
        let orig = |lens, wire_tool, canonical| {
            Some(OriginProjection {
                lens,
                wire_tool,
                canonical,
            })
        };

        // 1. Same-pin verbatim replay.
        assert_eq!(
            replay_disposition(
                orig(anthropic_v1, &w_edit, &c_edit),
                &c_edit,
                Some(&active_a1),
                &builtins
            ),
            ReplayDisposition::Verbatim {
                wire_tool: w_edit.clone()
            }
        );
        // 2. A matching wire name cannot vouch for a different version.
        assert!(matches!(
            replay_disposition(
                orig(anthropic_v1, &w_edit, &c_edit),
                &c_edit,
                Some(&active_a2),
                &builtins
            ),
            ReplayDisposition::FactualNote { .. }
        ));
        // 3. Cross-family switch (Anthropic Edit -> Google replace) emits FactualNote.
        assert!(matches!(
            replay_disposition(
                orig(anthropic_v1, &w_edit, &c_edit),
                &c_edit,
                Some(&active_g),
                &builtins
            ),
            ReplayDisposition::FactualNote { .. }
        ));
        // 4. Host-shell mismatch on shell emits FactualNote.
        assert!(matches!(
            replay_disposition(
                orig(anthropic_v1, &w_bash, &c_shell),
                &c_shell,
                Some(&active_cmd),
                &builtins
            ),
            ReplayDisposition::FactualNote { .. }
        ));
        // 5. External MCP tool replays Verbatim across lens switches.
        assert_eq!(
            replay_disposition(
                orig(anthropic_v1, &mcp, &mcp),
                &mcp,
                Some(&active_g),
                &builtins
            ),
            ReplayDisposition::Verbatim { wire_tool: mcp }
        );
        Ok(())
    }

    #[test]
    fn retain_offered_drops_filtered_tools_and_keeps_closed_empty_configured(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let vocab = LensVocabulary::from_pairs([
            ("read", "Read"),
            ("view_image", "view_image"),
            ("edit", "Edit"),
        ])?
        .with_closed(true);
        let text_only = vec![
            ToolDefinition {
                input_format: grapt_provider::ToolInputFormat::Json,
                name: "Read".into(),
                description: None,
                input_schema: r#"{"type":"object"}"#.into(),
            },
            ToolDefinition {
                input_format: grapt_provider::ToolInputFormat::Json,
                name: "Edit".into(),
                description: None,
                input_schema: r#"{"type":"object"}"#.into(),
            },
        ];
        let retained = vocab.retain_offered(&text_only);
        assert!(retained.offers_canonical("read") && retained.offers_canonical("edit"));
        assert!(!retained.offers_canonical("view_image"));
        assert!(!retained.allows_builtin("view_image"));
        assert!(retained.is_closed());
        let empty_retained = vocab.retain_offered(&[]);
        assert!(!empty_retained.is_empty());
        assert!(!empty_retained.allows_builtin("read"));
        Ok(())
    }

    fn lens_names(c: &CompiledLens) -> Vec<&str> {
        c.definitions().iter().map(|d| d.name.as_str()).collect()
    }

    fn decode_json(
        c: &CompiledLens,
        tool: &str,
        raw: &[u8],
    ) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        let input = grapt_runtime::BoundedToolInput::new(raw.to_vec())?;
        Ok(serde_json::from_slice(
            c.vocabulary().decode_wire_input(tool, input).as_bytes(),
        )?)
    }

    #[test]
    fn openai_lenses_specialize_freeform_shell_and_windows_honestly(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let base: Vec<ToolDefinition> = [
            "read",
            "read_lines",
            "subagent",
            "edit",
            "write",
            "patch",
            "apply_patch",
            "shell",
            "exec_command",
            "write_stdin",
            "glob",
            "grep",
            "list",
            "view_image",
        ]
        .into_iter()
        .map(def)
        .collect();
        let responses = wire_capabilities(
            ProtocolFamily::OpenAiResponses,
            true,
            true,
            false,
            false,
            true,
        );
        let openai_sh = CompiledLens::compile(
            LensPin::new(LensId::OpenAi, LensVersion::V1, HostShell::PosixSh),
            &responses,
            base.clone(),
        )?;
        assert_eq!(openai_sh.pin().wire_spelling(), "openai@1+sh");
        assert!(openai_sh.vocabulary().is_closed());
        assert_eq!(
            lens_names(&openai_sh),
            vec![
                "read",
                "apply_patch",
                "exec_command",
                "write_stdin",
                "glob",
                "grep",
                "list"
            ]
        );

        let shell_only_sh = CompiledLens::compile(
            LensPin::new(LensId::OpenAiShell, LensVersion::V1, HostShell::PosixSh),
            &responses,
            base.clone(),
        )?;
        assert_eq!(shell_only_sh.pin().wire_spelling(), "openai-shell@1+sh");
        assert_eq!(
            lens_names(&shell_only_sh),
            vec!["apply_patch", "exec_command", "write_stdin", "view_image"]
        );

        let shell_only_cmd = CompiledLens::compile(
            LensPin::new(LensId::OpenAiShell, LensVersion::V1, HostShell::WindowsCmd),
            &responses,
            base.clone(),
        )?;
        assert_eq!(
            lens_names(&shell_only_cmd),
            vec![
                "read",
                "apply_patch",
                "shell",
                "exec_command",
                "write_stdin",
                "glob",
                "grep",
                "list"
            ]
        );

        let compat_eph = wire_capabilities(
            ProtocolFamily::OpenAiCompatible,
            true,
            false,
            false,
            true,
            false,
        );
        let eph_base: Vec<ToolDefinition> = base
            .into_iter()
            .filter(|d| !matches!(d.name.as_str(), "exec_command" | "write_stdin"))
            .collect();
        let openai_compat_eph = CompiledLens::compile(
            LensPin::new(LensId::OpenAi, LensVersion::V1, HostShell::PosixSh),
            &compat_eph,
            eph_base,
        )?;
        assert_eq!(
            lens_names(&openai_compat_eph),
            vec!["read", "apply_patch", "shell", "glob", "grep", "list"]
        );
        Ok(())
    }

    fn anthropic_base_defs() -> Vec<ToolDefinition> {
        let with_props = |name: &str, props: &[&str], req: &[&str]| {
            ToolDefinition {
            name: name.to_owned(),
            description: Some(format!("{name} tool")),
            input_schema: serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "properties": props.iter().map(|p| ((*p).to_owned(), serde_json::json!({"type": "string"}))).collect::<serde_json::Map<_, _>>(),
                "required": req,
            })
            .to_string(),
            input_format: ToolInputFormat::Json,
        }
        };
        vec![
            with_props("read", &["path", "offset", "limit"], &["path"]),
            def("read_lines"),
            def("view_image"),
            with_props(
                "edit",
                &["path", "old_text", "new_text"],
                &["path", "old_text", "new_text"],
            ),
            with_props("write", &["path", "content"], &["path", "content"]),
            def("patch"),
            def("apply_patch"),
            def("glob"),
            def("grep"),
            def("list"),
            with_props("shell", &["command", "timeout_ms"], &["command"]),
            def("exec_command"),
            def("write_stdin"),
            with_props("subagent", &["task"], &["task"]),
            def("spawn_agent"),
            def("wait_agent"),
            def("web_fetch"),
        ]
    }

    #[test]
    fn anthropic_lens_lowers_names_schemas_and_windows_honestly(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let caps = wire_capabilities(
            ProtocolFamily::AnthropicMessages,
            true,
            false,
            false,
            false,
            true,
        );
        let posix = CompiledLens::compile(
            LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::PosixSh),
            &caps,
            anthropic_base_defs(),
        )?;
        assert_eq!(posix.pin().wire_spelling(), "anthropic@1+sh");
        assert!(posix.vocabulary().is_closed());
        assert_eq!(
            lens_names(&posix),
            vec!["Read", "Edit", "Write", "Glob", "Grep", "list", "Bash", "Agent", "WebFetch"]
        );
        let edit_schema = posix
            .definitions()
            .iter()
            .find(|d| d.name == "Edit")
            .ok_or("Edit")?
            .input_schema
            .as_str();
        assert!(
            edit_schema.contains(r#""file_path""#)
                && edit_schema.contains(r#""old_string""#)
                && edit_schema.contains(r#""new_string""#)
        );
        assert!(!edit_schema.contains(r#""old_text""#));
        let bash_schema = posix
            .definitions()
            .iter()
            .find(|d| d.name == "Bash")
            .ok_or("Bash")?
            .input_schema
            .as_str();
        assert!(bash_schema.contains(r#""timeout""#) && !bash_schema.contains(r#""timeout_ms""#));
        let agent_schema = posix
            .definitions()
            .iter()
            .find(|d| d.name == "Agent")
            .ok_or("Agent")?
            .input_schema
            .as_str();
        assert!(
            agent_schema.contains(r#""prompt""#) && agent_schema.contains(r#""subagent_type""#)
        );

        let win = CompiledLens::compile(
            LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::WindowsCmd),
            &caps,
            anthropic_base_defs(),
        )?;
        assert_eq!(win.pin().wire_spelling(), "anthropic@1+cmd");
        assert!(lens_names(&win).contains(&"shell") && !lens_names(&win).contains(&"Bash"));
        Ok(())
    }

    #[test]
    fn anthropic_lens_decodes_wire_inputs_and_passes_timeout(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let caps = wire_capabilities(
            ProtocolFamily::AnthropicMessages,
            true,
            false,
            false,
            false,
            true,
        );
        let posix = CompiledLens::compile(
            LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::PosixSh),
            &caps,
            anthropic_base_defs(),
        )?;
        let win = CompiledLens::compile(
            LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::WindowsCmd),
            &caps,
            anthropic_base_defs(),
        )?;
        let edit_out = decode_json(
            &posix,
            "edit",
            br#"{"file_path":"a.rs","old_string":"old","new_string":"new"}"#,
        )?;
        assert_eq!(
            edit_out,
            serde_json::json!({"path": "a.rs", "old_text": "old", "new_text": "new"})
        );
        let ambig = grapt_runtime::BoundedToolInput::new(
            br#"{"file_path":"a.rs","path":"b.rs","old_string":"x","new_string":"y"}"#.to_vec(),
        )?;
        assert_eq!(
            posix
                .vocabulary()
                .decode_wire_input("edit", ambig.clone())
                .as_bytes(),
            ambig.as_bytes()
        );
        assert_eq!(
            decode_json(
                &posix,
                "shell",
                br#"{"command":"cargo test","timeout":600000}"#
            )?["timeout_ms"],
            600_000
        );
        assert_eq!(
            decode_json(
                &posix,
                "shell",
                br#"{"command":"cargo test","timeout":600000,"run_in_background":true}"#
            )?,
            serde_json::json!({
                "command": "cargo test", "timeout_ms": 600_000, "run_in_background": true
            })
        );
        assert_eq!(
            decode_json(
                &posix,
                "shell",
                br#"{"command":"cargo test","timeout":900000}"#
            )?["timeout_ms"],
            900_000
        );
        assert_eq!(
            decode_json(&win, "shell", br#"{"command":"dir","timeout_ms":300000}"#)?["timeout_ms"],
            300_000
        );
        Ok(())
    }

    #[test]
    fn muse_lens_prunes_redundant_tools_keeps_async_subagents_and_passes_timeout(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let caps = wire_capabilities(
            ProtocolFamily::OpenAiCompatible,
            false,
            false,
            false,
            false,
            true,
        );
        let mut base: Vec<ToolDefinition> = [
            "read",
            "read_lines",
            "view_image",
            "edit",
            "write",
            "patch",
            "apply_patch",
            "glob",
            "grep",
            "list",
            "shell",
            "exec_command",
            "write_stdin",
            "subagent",
            "spawn_agent",
            "wait_agent",
            "web_fetch",
        ]
        .into_iter()
        .map(def)
        .collect();
        if let Some(w) = base.iter_mut().find(|d| d.name == "write") {
            w.description = Some("Prefer edit/patch for small changes.".to_owned());
        }
        let muse = CompiledLens::compile(
            LensPin::new(LensId::Muse, LensVersion::V1, HostShell::PosixSh),
            &caps,
            base,
        )?;
        assert_eq!(
            lens_names(&muse),
            vec![
                "read",
                "edit",
                "write",
                "glob",
                "grep",
                "list",
                "shell",
                "spawn_agent",
                "wait_agent",
                "web_fetch"
            ]
        );
        assert!(muse.vocabulary().is_closed());
        let write_desc = muse
            .definitions()
            .iter()
            .find(|d| d.name == "write")
            .and_then(|d| d.description.as_deref())
            .ok_or("write description")?;
        assert!(write_desc.contains("Prefer edit for small changes."));
        assert_eq!(
            decode_json(
                &muse,
                "shell",
                br#"{"command":"pytest","timeout_ms":300000}"#
            )?["timeout_ms"],
            300_000
        );
        for &id in LensId::ALL {
            if id.is_executable() {
                let pin = resolve_pin(
                    LensSelection::Pinned(id),
                    ModelToolFamily::Muse,
                    HostShell::PosixSh,
                    true,
                );
                assert_eq!(
                    pin.id, id,
                    "executable pinned lens {id} must resolve to itself"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn google_lens_lowers_names_gemini_schemas_windows_and_passes_timeout(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let caps = wire_capabilities(
            ProtocolFamily::GoogleGemini,
            true,
            false,
            false,
            false,
            true,
        );
        let mut base = anthropic_base_defs();
        if let Some(w) = base.iter_mut().find(|d| d.name == "write") {
            w.description = Some("Write a file. Prefer edit/patch for small changes.".into());
        }
        if let Some(r) = base.iter_mut().find(|d| d.name == "read") {
            r.input_schema = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","$id":"https://example.invalid/read","$comment":"note","type":"object","additionalProperties":false,"properties":{"path":{"type":"string"}},"required":["path"]}"#.into();
        }
        let posix = CompiledLens::compile(
            LensPin::new(LensId::Google, LensVersion::V1, HostShell::PosixSh),
            &caps,
            base.clone(),
        )?;
        assert_eq!(posix.pin().to_string(), "google@1+sh");
        assert!(posix.vocabulary().is_closed());
        let names = lens_names(&posix);
        for w in [
            "read_file",
            "replace",
            "write_file",
            "glob",
            "grep_search",
            "list_directory",
            "run_shell_command",
            "web_fetch",
            "spawn_agent",
            "wait_agent",
        ] {
            assert!(names.contains(&w), "{w} missing: {names:?}");
        }
        for d in [
            "read",
            "edit",
            "write",
            "grep",
            "list",
            "shell",
            "patch",
            "apply_patch",
            "exec_command",
            "write_stdin",
            "view_image",
            "subagent",
        ] {
            assert!(!names.contains(&d), "{d} leaked: {names:?}");
        }
        let r_schema = &posix
            .definitions()
            .iter()
            .find(|d| d.name == "read_file")
            .ok_or("read_file")?
            .input_schema;
        assert!(
            !r_schema.contains("$schema")
                && !r_schema.contains("$id")
                && !r_schema.contains("$comment")
                && r_schema.contains(r#""file_path""#)
        );
        let w_desc = posix
            .definitions()
            .iter()
            .find(|d| d.name == "write_file")
            .and_then(|d| d.description.as_deref())
            .unwrap_or_default();
        assert!(
            w_desc.contains("Prefer replace for small changes."),
            "{w_desc}"
        );
        let ed = decode_json(
            &posix,
            "edit",
            br#"{"file_path":"a.rs","old_string":"x","new_string":"y"}"#,
        )?;
        assert_eq!(
            (&ed["path"], &ed["old_text"], &ed["new_text"]),
            (
                &serde_json::json!("a.rs"),
                &serde_json::json!("x"),
                &serde_json::json!("y")
            )
        );
        assert_eq!(
            decode_json(
                &posix,
                "shell",
                br#"{"command":"pytest","timeout_ms":300000}"#
            )?["timeout_ms"],
            300_000
        );
        Ok(())
    }

    #[test]
    fn google_v2_shell_tracks_host_and_continuation() -> Result<(), Box<dyn std::error::Error>> {
        use HostShell::{PosixSh, WindowsCmd, WindowsPowerShell};
        for host in [PosixSh, WindowsCmd, WindowsPowerShell] {
            for (ephemeral, helper, plan_mode) in [
                (false, false, false),
                (true, false, false),
                (false, true, false),
                (false, false, true),
            ] {
                let caps = wire_capabilities(
                    ProtocolFamily::GoogleGemini,
                    true,
                    false,
                    false,
                    ephemeral,
                    true,
                );
                let policy = LensDropPolicy {
                    shell_continuation: !helper,
                    plan_mode,
                    ..LensDropPolicy::allow_all()
                };
                let pin = LensPin::new(LensId::Google, LensVersion::V2, host);
                let mut shell = def("shell");
                shell.description =
                    Some("Continues in the background and wakes you. Host: test".into());
                shell.input_schema = serde_json::json!({"type":"object","properties":{
                    "command":{"type":"string"},"timeout_ms":{"type":"integer"},
                    "run_in_background":{"type":"boolean"}
                }})
                .to_string();
                let lens = CompiledLens::compile_with_policy(pin, &caps, vec![shell], policy)?;
                let name = if host == PosixSh {
                    "run_command"
                } else {
                    "shell"
                };
                assert_eq!(lens.vocabulary().name_for("shell"), name);
                let def = lens
                    .definitions()
                    .iter()
                    .find(|d| d.name == name)
                    .ok_or("shell")?;
                let schema: serde_json::Value = serde_json::from_str(&def.input_schema)?;
                let fields = &schema["properties"];
                let persistent = !ephemeral && !helper && !plan_mode;
                let background = host == PosixSh && persistent;
                assert_eq!(
                    fields.get("run_in_background").is_some(),
                    host != PosixSh && persistent
                );
                let description = def.description.as_deref().ok_or("description")?;
                assert_eq!(description.contains("wakes"), persistent);
                assert!(description.ends_with("Host: test"));
                assert_eq!(fields.get("WaitMsBeforeAsync").is_some(), background);
                assert_eq!(fields.get("timeout_ms").is_some(), !background);
                assert_eq!(fields.get("command").is_some(), host != PosixSh);
                assert_eq!(fields.get("CommandLine").is_some(), host == PosixSh);
            }
        }
        Ok(())
    }

    fn google_v2_lens() -> Result<CompiledLens, Box<dyn std::error::Error>> {
        let pin = resolve_pin(
            LensSelection::Pinned(LensId::Google),
            ModelToolFamily::Unknown,
            HostShell::PosixSh,
            false,
        );
        assert_eq!(pin.to_string(), "google@2+sh");
        let caps = wire_capabilities(
            ProtocolFamily::GoogleGemini,
            true,
            false,
            false,
            false,
            true,
        );
        let mut defs = anthropic_base_defs();
        defs.extend(["send_message", "update_plan", "request_user_input"].map(def));
        let lens = CompiledLens::compile(pin, &caps, defs)?;
        assert_eq!(lens.pin(), pin);
        let names = lens_names(&lens);
        for tool in [
            "read_file",
            "edit_file",
            "write_file",
            "run_command",
            "glob",
            "grep",
            "list",
            "spawn_agent",
            "send_message",
            "update_plan",
            "request_user_input",
        ] {
            assert!(names.contains(&tool), "{tool}");
        }
        for tool in ["grep_search", "list_directory", "replace", "view_image"] {
            assert!(!names.contains(&tool));
        }
        Ok(lens)
    }

    #[test]
    fn google_v2_codecs_are_scoped_and_checked() -> Result<(), Box<dyn std::error::Error>> {
        use serde_json::json;
        let lens = google_v2_lens()?;
        let decode = |tool, args: serde_json::Value| -> Result<_, Box<dyn std::error::Error>> {
            let input = grapt_runtime::BoundedToolInput::new(serde_json::to_vec(&args)?)?;
            Ok(lens.vocabulary().decode_wire_input_checked(tool, input))
        };
        for (wire, canonical) in [
            (
                json!({"Path":"a","StartLine":3,"EndLine":5}),
                json!({"path":"a","offset":3,"limit":3}),
            ),
            (
                json!({"Path":"a","EndLine":2000}),
                json!({"path":"a","limit":2000}),
            ),
            (
                json!({"Path":"a","StartLine":9}),
                json!({"path":"a","offset":9}),
            ),
            (
                json!({"Path":"a","start_line":9,"endLine":9}),
                json!({"path":"a","offset":9,"limit":1}),
            ),
        ] {
            let WireDecodeResult::Decoded(input) = decode("read", wire)? else {
                return Err("read decode".into());
            };
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(input.as_bytes())?,
                canonical
            );
        }
        for start in [json!("9"), json!(0), json!(-1), json!(1.5), json!(null)] {
            assert!(matches!(
                decode("read", json!({"Path":"a","StartLine":start}))?,
                WireDecodeResult::Invalid(refusal::START_LINE)
            ));
        }
        for (start, end) in [(0, 1), (5, 4), (1, 2001), (1, u64::MAX)] {
            assert!(matches!(
                decode("read", json!({"Path":"a","StartLine":start,"EndLine":end}))?,
                WireDecodeResult::Invalid(_)
            ));
        }
        assert!(matches!(
            decode("edit", json!({"Path":"a","path":"b"}))?,
            WireDecodeResult::Ambiguous(_)
        ));
        assert_eq!(
            decode_json(
                &lens,
                "send_message",
                br#"{"Recipient":"id","Message":"text"}"#
            )?,
            json!({"target":"id","message":"text"})
        );
        assert_eq!(
            decode_json(
                &lens,
                "shell",
                br#"{"CommandLine":"pwd","toolSummary":"Where","WaitMsBeforeAsync":500}"#
            )?,
            json!({"command":"pwd","description":"Where","timeout_ms":500})
        );
        for ms in [499, 600001] {
            assert!(matches!(
                decode("shell", json!({"CommandLine":"pwd","WaitMsBeforeAsync":ms}))?,
                WireDecodeResult::Invalid(_)
            ));
        }
        let canonical = LensVocabulary::canonical();
        let input = grapt_runtime::BoundedToolInput::new(br#"{"Path":"x"}"#.to_vec())?;
        assert!(matches!(
            canonical.decode_wire_input_checked("read", input),
            WireDecodeResult::Unchanged(_)
        ));
        Ok(())
    }

    #[test]
    fn openai_terminal_pair_guard_requires_both_exec_command_and_write_stdin(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let full_defs: Vec<ToolDefinition> = [
            "read",
            "edit",
            "write",
            "patch",
            "apply_patch",
            "shell",
            "exec_command",
            "write_stdin",
            "glob",
            "grep",
            "list",
            "view_image",
        ]
        .into_iter()
        .map(def)
        .collect();
        let responses = wire_capabilities(
            ProtocolFamily::OpenAiResponses,
            true,
            true,
            false,
            false,
            true,
        );
        let without = |omit: &str| -> Vec<ToolDefinition> {
            full_defs
                .iter()
                .filter(|d| d.name != omit)
                .cloned()
                .collect()
        };
        for shell_only_posix in [false, true] {
            let compile = |defs, policy| {
                CompiledLens::compile_openai_with_policy(
                    HostShell::PosixSh,
                    &responses,
                    defs,
                    shell_only_posix,
                    policy,
                )
            };
            // Both present & allowed on persistent POSIX -> drops `shell`.
            let both_ok = compile(full_defs.clone(), LensDropPolicy::allow_all())?;
            assert!(
                !lens_names(&both_ok).contains(&"shell")
                    && lens_names(&both_ok).contains(&"exec_command")
                    && lens_names(&both_ok).contains(&"write_stdin")
            );
            // Missing either half in definitions -> retains `shell`.
            for omit in ["write_stdin", "exec_command"] {
                let kept = compile(without(omit), LensDropPolicy::allow_all())?;
                assert!(lens_names(&kept).contains(&"shell"), "omit {omit}");
            }
            // Disallowing either half in policy -> retains `shell`.
            for policy in [
                LensDropPolicy {
                    allow_write_stdin: false,
                    ..LensDropPolicy::allow_all()
                },
                LensDropPolicy {
                    allow_exec_command: false,
                    ..LensDropPolicy::allow_all()
                },
            ] {
                let kept = compile(full_defs.clone(), policy)?;
                assert!(lens_names(&kept).contains(&"shell"));
            }
            // Missing `apply_patch` in definitions -> retains `edit`/`write`/`patch`.
            let no_patch = compile(without("apply_patch"), LensDropPolicy::allow_all())?;
            assert!(["edit", "write", "patch"]
                .iter()
                .all(|n| lens_names(&no_patch).contains(n)));
        }
        Ok(())
    }

    #[test]
    fn openai_shell_only_requires_usable_shell_definitions_before_dropping_read_tools(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let base: Vec<ToolDefinition> = [
            "read",
            "apply_patch",
            "shell",
            "exec_command",
            "write_stdin",
            "glob",
            "grep",
            "list",
            "view_image",
        ]
        .into_iter()
        .map(def)
        .collect();
        let without = |omit: &str| -> Vec<ToolDefinition> {
            base.iter().filter(|d| d.name != omit).cloned().collect()
        };
        let persistent = wire_capabilities(
            ProtocolFamily::OpenAiResponses,
            true,
            true,
            false,
            false,
            true,
        );
        for omit in ["write_stdin", "exec_command"] {
            let kept = CompiledLens::compile_openai_with_policy(
                HostShell::PosixSh,
                &persistent,
                without(omit),
                true,
                LensDropPolicy::allow_all(),
            )?;
            assert!(
                ["shell", "read", "glob", "grep", "list"]
                    .iter()
                    .all(|n| lens_names(&kept).contains(n)),
                "omit {omit} blinded openai-shell@1"
            );
        }
        let ephemeral = wire_capabilities(
            ProtocolFamily::OpenAiResponses,
            true,
            true,
            false,
            true,
            false,
        );
        let eph_no_shell = CompiledLens::compile_openai_with_policy(
            HostShell::PosixSh,
            &ephemeral,
            without("shell"),
            true,
            LensDropPolicy::allow_all(),
        )?;
        assert!(["read", "glob", "grep", "list"]
            .iter()
            .all(|n| lens_names(&eph_no_shell).contains(n)));
        Ok(())
    }

    #[test]
    fn google_lens_windows_auto_and_version_guard() -> Result<(), Box<dyn std::error::Error>> {
        let caps = wire_capabilities(
            ProtocolFamily::GoogleGemini,
            true,
            false,
            false,
            false,
            true,
        );
        let base = anthropic_base_defs();
        let win = CompiledLens::compile(
            LensPin::new(LensId::Google, LensVersion::V1, HostShell::WindowsCmd),
            &caps,
            base.clone(),
        )?;
        assert!(
            lens_names(&win).contains(&"shell") && !lens_names(&win).contains(&"run_shell_command")
        );
        assert!(CompiledLens::compile(
            LensPin::new(
                LensId::Google,
                LensVersion::new(3).ok_or("v3")?,
                HostShell::PosixSh
            ),
            &caps,
            base
        )
        .is_err());
        Ok(())
    }
}
