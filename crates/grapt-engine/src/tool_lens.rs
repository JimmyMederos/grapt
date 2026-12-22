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
const SHELL_TOOL: &str = "shell";
const EXEC_COMMAND_TOOL: &str = "exec_command";
const WRITE_STDIN_TOOL: &str = "write_stdin";
const VIEW_IMAGE_TOOL: &str = "view_image";
const SUBAGENT_TOOL: &str = "subagent";
const WEB_FETCH_TOOL: &str = "web_fetch";
const RETIRED_CANONICAL_TOOLS: &[&str] = &["read_lines", "subagent"];
const OPENAI_SHELL_ONLY_POSIX_DROPS: &[&str] = &["read", "glob", "grep", "list"];
const ASYNC_SUBAGENT_TOOLS: &[&str] = &[
    "spawn_agent",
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
/// `LensSelection::Auto` remains on `canonical@1`/`canonical@2` until PR 7
/// promotes benchmark-verified families. Explicit `openai` and `openai-shell`
/// pins activate `openai@1` and the POSIX shell-only A/B arm `openai-shell@1`.
pub const fn resolve_pin(
    selection: LensSelection,
    _family: ModelToolFamily,
    host: HostShell,
    retire_legacy: bool,
) -> LensPin {
    match selection {
        LensSelection::Pinned(LensId::Anthropic) => {
            LensPin::new(LensId::Anthropic, LensVersion::V1, host)
        }
        LensSelection::Pinned(LensId::OpenAi) => {
            LensPin::new(LensId::OpenAi, LensVersion::V1, host)
        }
        LensSelection::Pinned(LensId::OpenAiShell) => {
            LensPin::new(LensId::OpenAiShell, LensVersion::V1, host)
        }
        LensSelection::Auto
        | LensSelection::Pinned(LensId::Canonical | LensId::Google | LensId::Muse) => {
            if retire_legacy {
                LensPin::canonical_current(host)
            } else {
                LensPin::canonical_legacy(host)
            }
        }
    }
}

/// Bounded scalar clamp rule applied during wire-to-canonical argument decoding
/// (for example clamping Claude-style `Bash` `timeout` in `120_001..=600_000` ms
/// down to Grapt's strict 120,000 ms bound without widening execution limits).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParamClamp {
    max: u64,
    accept_up_to: u64,
}

/// Outcome of decoding a direct model call's wire JSON parameters under an
/// active [`LensVocabulary`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireDecodeResult {
    /// No parameter rename or clamp applied.
    Unchanged(grapt_runtime::BoundedToolInput),
    /// Wire parameters were decoded (and/or safely clamped) to canonical keys.
    Decoded(grapt_runtime::BoundedToolInput),
    /// Both a wire alias and its canonical key were present simultaneously.
    /// The input is returned untouched so callers can refuse without partial repair.
    Ambiguous(grapt_runtime::BoundedToolInput),
    /// Re-encoding the decoded JSON exceeded [`grapt_runtime::BoundedToolInput`].
    BoundExceeded(grapt_runtime::BoundedToolInput),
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
    /// Per canonical tool: `canonical_param -> clamp`.
    param_clamps: BTreeMap<String, BTreeMap<String, ParamClamp>>,
    closed: bool,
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
            param_clamps: BTreeMap::new(),
            closed: false,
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
            param_clamps: BTreeMap::new(),
            closed: false,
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
        let param_clamps = self
            .param_clamps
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
            param_clamps,
            closed: self.closed,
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

    fn with_tool_param_clamp(
        mut self,
        canonical_tool: &str,
        canonical_param: &str,
        max: u64,
        accept_up_to: u64,
    ) -> Self {
        if !self.canonical_to_wire.contains_key(canonical_tool) {
            return self;
        }
        self.param_clamps
            .entry(canonical_tool.to_owned())
            .or_default()
            .insert(canonical_param.to_owned(), ParamClamp { max, accept_up_to });
        self
    }

    /// Model-facing wire parameter name for `(canonical_tool, canonical_param)`.
    pub fn wire_param_for<'a>(&'a self, canonical_tool: &str, canonical_param: &'a str) -> &'a str {
        self.param_canonical_to_wire
            .get(canonical_tool)
            .and_then(|map| map.get(canonical_param))
            .map_or(canonical_param, String::as_str)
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
    /// parameter names (and apply declared safe clamps) before canonical
    /// `call_repair`, hooks, and `prepare_effect`, distinguishing ambiguity and
    /// size-bound overflow so callers can refuse cleanly without partial repair.
    pub fn decode_wire_input_checked(
        &self,
        canonical_tool: &str,
        input: grapt_runtime::BoundedToolInput,
    ) -> WireDecodeResult {
        let renames = self.param_wire_to_canonical.get(canonical_tool);
        let clamps = self.param_clamps.get(canonical_tool);
        if renames.is_none() && clamps.is_none() {
            return WireDecodeResult::Unchanged(input);
        }
        let Ok(serde_json::Value::Object(mut obj)) =
            serde_json::from_slice::<serde_json::Value>(input.as_bytes())
        else {
            return WireDecodeResult::Unchanged(input);
        };
        if let Some(map) = renames {
            for (wire_key, canonical_key) in map {
                if wire_key != canonical_key
                    && obj.contains_key(wire_key)
                    && obj.contains_key(canonical_key)
                {
                    return WireDecodeResult::Ambiguous(input);
                }
            }
        }
        let mut changed = false;
        if let Some(map) = renames {
            for (wire_key, canonical_key) in map {
                if wire_key != canonical_key {
                    if let Some(value) = obj.remove(wire_key) {
                        obj.insert(canonical_key.clone(), value);
                        changed = true;
                    }
                }
            }
        }
        if let Some(clamp_map) = clamps {
            for (canonical_key, clamp) in clamp_map {
                if let Some(serde_json::Value::Number(num)) = obj.get(canonical_key) {
                    if let Some(v) = num.as_u64() {
                        if v > clamp.max && v <= clamp.accept_up_to {
                            obj.insert(
                                canonical_key.clone(),
                                serde_json::Value::Number(serde_json::Number::from(clamp.max)),
                            );
                            changed = true;
                        }
                    }
                }
            }
        }
        if !changed {
            return WireDecodeResult::Unchanged(input);
        }
        let Ok(encoded) = serde_json::to_vec(&serde_json::Value::Object(obj)) else {
            return WireDecodeResult::Unchanged(input);
        };
        match grapt_runtime::BoundedToolInput::new(encoded) {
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
        match self.decode_wire_input_checked(canonical_tool, input) {
            WireDecodeResult::Unchanged(v)
            | WireDecodeResult::Decoded(v)
            | WireDecodeResult::Ambiguous(v)
            | WireDecodeResult::BoundExceeded(v) => v,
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
        && active.vocabulary.offers_canonical(canonical_str)
        && active.vocabulary.name_for(canonical_str) == origin_wire;
    // Until bidirectional argument codecs land in PR 3+, only cross-pin
    // switches that stay within the same lens family and preserve wire name and
    // argument schema (e.g. version bump or non-shell host change) project;
    // cross-family or renamed switches downgrade to a bounded FactualNote so
    // origin arguments are never replayed under an incompatible schema.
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
        // 2. Same-family version bump with identical wire shape projects safely.
        assert_eq!(
            replay_disposition(
                orig(anthropic_v1, &w_edit, &c_edit),
                &c_edit,
                Some(&active_a2),
                &builtins
            ),
            ReplayDisposition::Projected {
                wire_tool: w_edit.clone()
            }
        );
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
        fn names(c: &CompiledLens) -> Vec<&str> {
            c.definitions().iter().map(|d| d.name.as_str()).collect()
        }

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
            names(&openai_sh),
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
            names(&shell_only_sh),
            vec!["apply_patch", "exec_command", "write_stdin", "view_image"]
        );

        // Windows retains native Rust read/glob/grep/list and honest shell even on openai-shell.
        let shell_only_cmd = CompiledLens::compile(
            LensPin::new(LensId::OpenAiShell, LensVersion::V1, HostShell::WindowsCmd),
            &responses,
            base.clone(),
        )?;
        assert_eq!(
            names(&shell_only_cmd),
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

        // Non-freeform route retains patch/edit/write; ephemeral POSIX retains shell.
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
            names(&openai_compat_eph),
            vec!["read", "edit", "write", "patch", "shell", "glob", "grep", "list"]
        );
        Ok(())
    }

    #[test]
    fn anthropic_lens_lowers_names_schemas_and_windows_honestly(
    ) -> Result<(), Box<dyn std::error::Error>> {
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
        let base = vec![
            with_props("read", &["path", "offset", "limit"], &["path"]),
            with_props("read_lines", &["path"], &["path"]),
            with_props(
                "edit",
                &["path", "old_text", "new_text", "replace_all"],
                &["path", "old_text", "new_text"],
            ),
            with_props("write", &["path", "content"], &["path", "content"]),
            with_props("patch", &["operations"], &["operations"]),
            with_props("apply_patch", &["input"], &["input"]),
            with_props("glob", &["pattern", "path"], &["pattern"]),
            with_props("grep", &["pattern", "path"], &["pattern"]),
            with_props("shell", &["command", "timeout_ms"], &["command"]),
            with_props("exec_command", &["cmd"], &["cmd"]),
            with_props("write_stdin", &["session_id"], &["session_id"]),
            with_props("view_image", &["path"], &["path"]),
            with_props("subagent", &["task"], &["task"]),
            with_props("spawn_agent", &["message"], &["message"]),
            with_props("wait_agent", &["timeout_ms"], &[]),
            with_props("web_fetch", &["url"], &["url"]),
        ];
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
            base.clone(),
        )?;
        let names: Vec<_> = posix
            .definitions()
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["Read", "Edit", "Write", "Glob", "Grep", "Bash", "Agent", "WebFetch"]
        );
        assert!(posix.vocabulary().is_closed() && posix.vocabulary().has_projected_renames());

        let edit_def = posix
            .definitions()
            .iter()
            .find(|d| d.name == "Edit")
            .ok_or("Edit")?;
        assert!(
            edit_def.input_schema.contains(r#""file_path""#)
                && edit_def.input_schema.contains(r#""old_string""#)
        );
        assert!(!edit_def.input_schema.contains(r#""old_text""#));

        // Windows +cmd keeps honest `shell` (never `Bash`).
        let win = CompiledLens::compile(
            LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::WindowsCmd),
            &caps,
            base,
        )?;
        let win_names: Vec<_> = win.definitions().iter().map(|d| d.name.as_str()).collect();
        assert!(win_names.contains(&"shell") && !win_names.contains(&"Bash"));
        Ok(())
    }

    #[test]
    fn anthropic_lens_decodes_wire_inputs_and_clamps_timeout(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let caps = wire_capabilities(
            ProtocolFamily::AnthropicMessages,
            true,
            false,
            false,
            false,
            true,
        );
        let mk = |name: &str, schema: &str| ToolDefinition {
            name: name.to_owned(),
            description: None,
            input_schema: schema.to_owned(),
            input_format: grapt_provider::ToolInputFormat::Json,
        };
        let base = vec![
            mk(
                "edit",
                r#"{"type":"object","properties":{"path":{"type":"string"},"old_text":{"type":"string"},"new_text":{"type":"string"}},"required":["path","old_text","new_text"]}"#,
            ),
            mk(
                "shell",
                r#"{"type":"object","properties":{"command":{"type":"string"},"timeout_ms":{"type":"integer"}},"required":["command"]}"#,
            ),
        ];
        let posix = CompiledLens::compile(
            LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::PosixSh),
            &caps,
            base.clone(),
        )?;
        let win = CompiledLens::compile(
            LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::WindowsCmd),
            &caps,
            base,
        )?;
        // Decode Edit wire args -> canonical; ambiguous colliding keys stay untouched.
        let wire_edit = grapt_runtime::BoundedToolInput::new(
            br#"{"file_path":"a.rs","old_string":"x","new_string":"y"}"#.to_vec(),
        )?;
        let decoded = posix.vocabulary().decode_wire_input("edit", wire_edit);
        let val: serde_json::Value = serde_json::from_slice(decoded.as_bytes())?;
        assert_eq!(val["path"], "a.rs");
        assert_eq!(val["old_text"], "x");
        assert_eq!(val["new_text"], "y");

        let ambig = grapt_runtime::BoundedToolInput::new(
            br#"{"file_path":"a.rs","path":"b.rs","old_string":"x","new_string":"y"}"#.to_vec(),
        )?;
        let ambig_out = posix.vocabulary().decode_wire_input("edit", ambig.clone());
        assert_eq!(ambig_out.as_bytes(), ambig.as_bytes());

        // Bash timeout clamps 120_001..=600_000 -> 120_000, leaves > 600_000 untouched.
        let bash_in = grapt_runtime::BoundedToolInput::new(
            br#"{"command":"cargo test","timeout":300000}"#.to_vec(),
        )?;
        let bash_out: serde_json::Value = serde_json::from_slice(
            posix
                .vocabulary()
                .decode_wire_input("shell", bash_in)
                .as_bytes(),
        )?;
        assert_eq!(bash_out["timeout_ms"], 120_000);
        let bash_huge = grapt_runtime::BoundedToolInput::new(
            br#"{"command":"cargo test","timeout":900000}"#.to_vec(),
        )?;
        let bash_huge_out: serde_json::Value = serde_json::from_slice(
            posix
                .vocabulary()
                .decode_wire_input("shell", bash_huge)
                .as_bytes(),
        )?;
        assert_eq!(bash_huge_out["timeout_ms"], 900_000);

        // Windows anthropic@1+cmd keeps `shell` and still clamps timeout_ms 120_001..=600_000 -> 120_000.
        let win_shell_in = grapt_runtime::BoundedToolInput::new(
            br#"{"command":"dir","timeout_ms":300000}"#.to_vec(),
        )?;
        let win_shell_out: serde_json::Value = serde_json::from_slice(
            win.vocabulary()
                .decode_wire_input("shell", win_shell_in)
                .as_bytes(),
        )?;
        assert_eq!(win_shell_out["timeout_ms"], 120_000);
        Ok(())
    }
}
