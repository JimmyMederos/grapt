//! Built-in ToolLens compilation (`canonical@1/@2`, `openai@1`, `openai-shell@1`,
//! `anthropic@1`, and `muse@1`), policy-aware drop gating, and wire schema lowering.

use grapt_provider::ToolDefinition;
use grapt_types::tool_lens::{HostShell, LensId, LensPin, LensVersion, WireCaps};

use super::{
    LensVocabulary, ToolLensError, APPLY_PATCH_TOOL, ASYNC_SUBAGENT_TOOLS, EDIT_TOOL,
    EXEC_COMMAND_TOOL, GLOB_TOOL, GREP_TOOL, OPENAI_SHELL_ONLY_POSIX_DROPS, PATCH_TOOL, READ_TOOL,
    RETIRED_CANONICAL_TOOLS, SHELL_TOOL, SUBAGENT_TOOL, VIEW_IMAGE_TOOL, WEB_FETCH_TOOL,
    WRITE_STDIN_TOOL, WRITE_TOOL,
};

/// Policy/mode availability of replacement tools used by reduced lenses so a
/// lens never drops a canonical tool unless its replacement is usable under the
/// active Session preset, agent tool list, and mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LensDropPolicy {
    pub allow_apply_patch: bool,
    pub allow_edit_write: bool,
    pub allow_shell: bool,
    pub allow_exec_command: bool,
    pub allow_shell_read: bool,
    pub allow_multimodal_read: bool,
    pub allow_subagent: bool,
    pub plan_mode: bool,
}

#[cfg(test)]
impl LensDropPolicy {
    /// Default policy where every replacement built-in is available.
    pub const fn allow_all() -> Self {
        Self {
            allow_apply_patch: true,
            allow_edit_write: true,
            allow_shell: true,
            allow_exec_command: true,
            allow_shell_read: true,
            allow_multimodal_read: true,
            allow_subagent: true,
            plan_mode: false,
        }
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
    /// Compile any executable [`LensPin`] against the target's [`WireCaps`]
    /// assuming all replacements are permitted.
    #[cfg(test)]
    pub fn compile(
        pin: LensPin,
        caps: &WireCaps,
        definitions: Vec<ToolDefinition>,
    ) -> Result<Self, ToolLensError> {
        Self::compile_with_policy(pin, caps, definitions, LensDropPolicy::allow_all())
    }

    /// Compile any executable [`LensPin`] with policy-aware replacement checks
    /// so Plan mode, read-only presets, and tool-restricted agents never lose
    /// reading, editing, or git inspection capabilities.
    pub fn compile_with_policy(
        pin: LensPin,
        caps: &WireCaps,
        definitions: Vec<ToolDefinition>,
        policy: LensDropPolicy,
    ) -> Result<Self, ToolLensError> {
        match pin.id {
            LensId::Canonical => Self::compile_canonical(pin.version, pin.host, caps, definitions),
            LensId::Anthropic => {
                Self::compile_anthropic_with_policy(pin.host, caps, definitions, policy)
            }
            LensId::OpenAi => {
                Self::compile_openai_with_policy(pin.host, caps, definitions, false, policy)
            }
            LensId::OpenAiShell => {
                Self::compile_openai_with_policy(pin.host, caps, definitions, true, policy)
            }
            LensId::Muse => Self::compile_muse_with_policy(pin.host, caps, definitions, policy),
            LensId::Google => Err(ToolLensError::UnavailableLens { id: pin.id }),
        }
    }

    /// Reserve additional canonical built-in names (for example ephemeral-
    /// excluded built-ins like `exec_command`) on a closed lens vocabulary.
    pub fn with_reserved_builtins<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        if self.vocabulary.is_closed() {
            self.vocabulary = self.vocabulary.with_reserved_builtins(names);
        }
        self
    }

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

    /// Compile `openai@1` (default OpenAI/Codex surface) or `openai-shell@1`
    /// (POSIX shell-only A/B arm) with a closed vocabulary.
    ///
    /// - When `caps.freeform_text_tools` is true, `apply_patch` is the sole
    ///   file-mutation surface (`edit`, `write`, `patch` are withheld). On
    ///   routes without freeform grammar support, `patch`/`edit`/`write` stay
    ///   offered and `apply_patch` is withheld so the model can still edit.
    /// - On non-ephemeral POSIX (`HostShell::PosixSh`), `exec_command` +
    ///   `write_stdin` replace one-shot `shell`. In ephemeral mode or on
    ///   Windows (`+cmd`), `shell` remains offered honestly.
    /// - `openai@1` keeps unified multimodal `read` (`glob`/`grep`/`list`) and
    ///   drops redundant `view_image`. `openai-shell@1` on POSIX drops
    ///   `read`/`glob`/`grep`/`list` while retaining `view_image`; on Windows
    ///   it retains native Rust `read`/`glob`/`grep`/`list` per Invariant 7.
    pub fn compile_openai_with_policy(
        host: HostShell,
        caps: &WireCaps,
        mut definitions: Vec<ToolDefinition>,
        shell_only_posix: bool,
        policy: LensDropPolicy,
    ) -> Result<Self, ToolLensError> {
        let all_builtin_names: Vec<String> = definitions.iter().map(|d| d.name.clone()).collect();
        let has_exec = definitions
            .iter()
            .any(|tool| tool.name == EXEC_COMMAND_TOOL);
        let use_freeform_patch = caps.freeform_text_tools && policy.allow_apply_patch;
        let drop_shell = !caps.ephemeral
            && host == HostShell::PosixSh
            && !policy.plan_mode
            && policy.allow_exec_command
            && has_exec;
        let drop_posix_read_tools = shell_only_posix
            && host == HostShell::PosixSh
            && !policy.plan_mode
            && policy.allow_shell_read;
        let drop_view_image = !drop_posix_read_tools && policy.allow_multimodal_read;
        definitions.retain(|tool| {
            let name = tool.name.as_str();
            if RETIRED_CANONICAL_TOOLS.contains(&name) {
                return false;
            }
            if use_freeform_patch {
                if matches!(name, PATCH_TOOL | EDIT_TOOL | WRITE_TOOL) {
                    return false;
                }
            } else if name == APPLY_PATCH_TOOL {
                return false;
            }
            if policy.plan_mode && matches!(name, EXEC_COMMAND_TOOL | "write_stdin") {
                return false;
            }
            if drop_shell && name == SHELL_TOOL {
                return false;
            }
            if drop_posix_read_tools && OPENAI_SHELL_ONLY_POSIX_DROPS.contains(&name) {
                return false;
            }
            if drop_view_image && name == VIEW_IMAGE_TOOL {
                return false;
            }
            true
        });
        let pairs: Vec<(String, String)> = definitions
            .iter()
            .map(|tool| (tool.name.clone(), tool.name.clone()))
            .collect();
        let vocabulary = LensVocabulary::from_pairs(pairs)?
            .with_closed(true)
            .with_reserved_builtins(all_builtin_names);
        let id = if shell_only_posix {
            LensId::OpenAiShell
        } else {
            LensId::OpenAi
        };
        Ok(Self {
            pin: LensPin::new(id, LensVersion::V1, host),
            vocabulary,
            definitions,
        })
    }

    /// Compile `anthropic@1` (Claude-native wire surface) with a closed
    /// vocabulary and bidirectional wire-parameter codec.
    ///
    /// - Renames core tools (`Read`, `Edit`, `Write`, `Glob`, `Grep`, `WebFetch`,
    ///   blocking `Agent`, and on POSIX `Bash`; Windows `+cmd` keeps honest `shell`
    ///   per Invariant 7).
    /// - Lowers wire schemas (`file_path`, `old_string`, `new_string`, `prompt`,
    ///   and `timeout` on POSIX `Bash` with safe clamping `120_001..=600_000 -> 120_000`).
    /// - Drops redundant `patch`/`apply_patch`, `exec_command`/`write_stdin`,
    ///   `view_image`, and async subagent tools only when their replacements are
    ///   permitted by policy/mode.
    pub fn compile_anthropic_with_policy(
        host: HostShell,
        caps: &WireCaps,
        mut definitions: Vec<ToolDefinition>,
        policy: LensDropPolicy,
    ) -> Result<Self, ToolLensError> {
        let all_builtin_names: Vec<String> = definitions.iter().map(|d| d.name.clone()).collect();
        let posix = host == HostShell::PosixSh;
        let has_subagent = !caps.ephemeral
            && !policy.plan_mode
            && policy.allow_subagent
            && definitions.iter().any(|d| d.name == SUBAGENT_TOOL);
        let drop_async_subagents = has_subagent || policy.plan_mode;
        // Require BOTH edit + write AND shell (for delete/rename) before dropping
        // patch tools in Implement mode; Plan mode always omits patch tools.
        let drop_patch_tools = policy.plan_mode || (policy.allow_edit_write && policy.allow_shell);
        // Drop exec_command + write_stdin when Bash/shell covers execution, in Plan
        // mode, or when exec_command itself is withheld (prevents orphaned write_stdin).
        let drop_exec_tools = policy.plan_mode || policy.allow_shell || !policy.allow_exec_command;
        let drop_view_image = policy.allow_multimodal_read;
        let keep_freeform_apply_patch =
            !drop_patch_tools && caps.freeform_text_tools && policy.allow_apply_patch;
        let keep_structured_patch = !drop_patch_tools && !keep_freeform_apply_patch;
        definitions.retain(|tool| {
            let name = tool.name.as_str();
            if name == "read_lines" {
                return false;
            }
            if name == APPLY_PATCH_TOOL && !keep_freeform_apply_patch {
                return false;
            }
            if name == PATCH_TOOL && !keep_structured_patch {
                return false;
            }
            if drop_exec_tools && matches!(name, EXEC_COMMAND_TOOL | WRITE_STDIN_TOOL) {
                return false;
            }
            if drop_view_image && name == VIEW_IMAGE_TOOL {
                return false;
            }
            if drop_async_subagents && ASYNC_SUBAGENT_TOOLS.contains(&name) {
                return false;
            }
            if !has_subagent && name == SUBAGENT_TOOL {
                return false;
            }
            true
        });

        let has_edit = policy.allow_edit_write && definitions.iter().any(|d| d.name == EDIT_TOOL);
        let has_patch = definitions.iter().any(|d| d.name == PATCH_TOOL);
        let mut pairs = Vec::with_capacity(definitions.len());
        for def in &mut definitions {
            let canonical = def.name.clone();
            let (wire, renames) = anthropic_wire_spec(&canonical, posix);
            if wire != canonical.as_str() {
                def.name = wire.to_owned();
            }
            if !renames.is_empty() {
                def.input_schema = lower_schema_property_names(&def.input_schema, renames);
            }
            if canonical == SUBAGENT_TOOL {
                def.input_schema = inject_nullable_subagent_type(&def.input_schema);
            }
            if let Some(description) = def.description.as_mut() {
                lower_anthropic_description(&canonical, posix, has_edit, has_patch, description);
            }
            pairs.push((canonical, def.name.clone()));
        }

        let mut vocabulary = LensVocabulary::from_pairs(pairs)?
            .with_closed(true)
            .with_reserved_builtins(all_builtin_names)
            .with_tool_param_renames(READ_TOOL, &[("path", "file_path")])
            .with_tool_param_renames(
                EDIT_TOOL,
                &[
                    ("path", "file_path"),
                    ("old_text", "old_string"),
                    ("new_text", "new_string"),
                ],
            )
            .with_tool_param_renames(WRITE_TOOL, &[("path", "file_path")])
            .with_tool_param_renames(
                SUBAGENT_TOOL,
                &[("task", "prompt"), ("agent_type", "subagent_type")],
            );
        vocabulary = vocabulary.with_tool_param_clamp(SHELL_TOOL, "timeout_ms", 120_000, 600_000);
        if posix {
            vocabulary =
                vocabulary.with_tool_param_renames(SHELL_TOOL, &[("timeout_ms", "timeout")]);
        }

        Ok(Self {
            pin: LensPin::new(LensId::Anthropic, LensVersion::V1, host),
            vocabulary,
            definitions,
        })
    }

    /// Compile `muse@1` (format-native, low-schema-overhead surface for Muse
    /// and local Glimmer models) with a closed vocabulary, honest native shell,
    /// multimodal `read`, asynchronous `spawn_agent` + `wait_agent` per
    /// architecture section 3.4, and policy-aware drop gating.
    pub fn compile_muse_with_policy(
        host: HostShell,
        caps: &WireCaps,
        mut definitions: Vec<ToolDefinition>,
        policy: LensDropPolicy,
    ) -> Result<Self, ToolLensError> {
        let all_builtin_names: Vec<String> = definitions.iter().map(|d| d.name.clone()).collect();
        // Require edit + write AND shell (for delete/rename) before dropping
        // patch tools in Implement mode; Plan mode always omits patch tools.
        let drop_patch_tools = policy.plan_mode || (policy.allow_edit_write && policy.allow_shell);
        let drop_exec_tools = policy.plan_mode || policy.allow_shell || !policy.allow_exec_command;
        let drop_view_image = policy.allow_multimodal_read;
        let keep_freeform_apply_patch =
            !drop_patch_tools && caps.freeform_text_tools && policy.allow_apply_patch;
        let keep_structured_patch = !drop_patch_tools && !keep_freeform_apply_patch;
        definitions.retain(|tool| {
            let name = tool.name.as_str();
            if RETIRED_CANONICAL_TOOLS.contains(&name) {
                return false;
            }
            if name == APPLY_PATCH_TOOL && !keep_freeform_apply_patch {
                return false;
            }
            if name == PATCH_TOOL && !keep_structured_patch {
                return false;
            }
            if drop_exec_tools && matches!(name, EXEC_COMMAND_TOOL | WRITE_STDIN_TOOL) {
                return false;
            }
            if drop_view_image && name == VIEW_IMAGE_TOOL {
                return false;
            }
            true
        });

        let has_edit = policy.allow_edit_write && definitions.iter().any(|d| d.name == EDIT_TOOL);
        let has_patch = definitions.iter().any(|d| d.name == PATCH_TOOL);
        let mut pairs = Vec::with_capacity(definitions.len());
        for def in &mut definitions {
            let canonical = def.name.clone();
            if let Some(description) = def.description.as_mut() {
                lower_muse_description(&canonical, has_edit, has_patch, description);
            }
            pairs.push((canonical, def.name.clone()));
        }

        let vocabulary = LensVocabulary::from_pairs(pairs)?
            .with_closed(true)
            .with_reserved_builtins(all_builtin_names)
            .with_tool_param_clamp(SHELL_TOOL, "timeout_ms", 120_000, 600_000);

        Ok(Self {
            pin: LensPin::new(LensId::Muse, LensVersion::V1, host),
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

/// Rewrite top-level `properties` keys and `required` entries in a flat JSON
/// Schema according to `(canonical_param, wire_param)` renames.
fn lower_schema_property_names(schema: &str, renames: &[(&str, &str)]) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(schema) else {
        return schema.to_owned();
    };
    let Some(obj) = value.as_object_mut() else {
        return schema.to_owned();
    };
    if let Some(serde_json::Value::Object(props)) = obj.get_mut("properties") {
        for &(canonical, wire) in renames {
            if canonical != wire {
                if let Some(prop) = props.remove(canonical) {
                    props.insert(wire.to_owned(), prop);
                }
            }
        }
    }
    if let Some(serde_json::Value::Array(req)) = obj.get_mut("required") {
        for item in req.iter_mut() {
            if let Some(name) = item.as_str() {
                if let Some(&(_, wire)) = renames.iter().find(|&&(c, _)| c == name) {
                    *item = serde_json::Value::String(wire.to_owned());
                }
            }
        }
    }
    serde_json::to_string(&value).unwrap_or_else(|_| schema.to_owned())
}

/// Inject optional nullable `subagent_type` onto `Agent`'s lowered schema so
/// primary-only agents can select a child role while keeping `canonical@1`'s
/// `subagent` schema byte-identical and preserving strict-mode nullability.
fn inject_nullable_subagent_type(schema: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(schema) else {
        return schema.to_owned();
    };
    let Some(props) = value
        .as_object_mut()
        .and_then(|obj| obj.get_mut("properties"))
        .and_then(serde_json::Value::as_object_mut)
    else {
        return schema.to_owned();
    };
    props.entry("subagent_type".to_owned()).or_insert_with(|| {
        serde_json::json!({
            "type": ["string", "null"],
            "minLength": 1,
            "description": "Role name from the agent definitions; null inherits a child-capable parent; primary agents must name a subagent."
        })
    });
    serde_json::to_string(&value).unwrap_or_else(|_| schema.to_owned())
}

/// Keep `muse@1` tool descriptions consistent with omitted patch tools.
fn lower_muse_description(
    canonical: &str,
    has_edit: bool,
    has_patch: bool,
    description: &mut String,
) {
    if canonical == WRITE_TOOL {
        let replacement = match (has_edit, has_patch) {
            (true, true) => "Prefer edit/patch for small changes.",
            (true, false) => "Prefer edit for small changes.",
            (false, true) => "Prefer patch for small changes.",
            (false, false) => "",
        };
        *description = description
            .replace("Prefer edit/patch for small changes.", replacement)
            .trim_end()
            .to_owned();
    }
}

/// Keep anthropic@1 tool descriptions consistent with lowered wire parameter
/// names and omitted patch tools so schemas and descriptions never contradict.
fn lower_anthropic_description(
    canonical: &str,
    posix: bool,
    has_edit: bool,
    has_patch: bool,
    description: &mut String,
) {
    match canonical {
        EDIT_TOOL => {
            *description = description
                .replace("old_text", "old_string")
                .replace("new_text", "new_string");
        }
        WRITE_TOOL => {
            let replacement = match (has_edit, has_patch) {
                (true, true) => "Prefer Edit/patch for small changes.",
                (true, false) => "Prefer Edit for small changes.",
                (false, true) => "Prefer patch for small changes.",
                (false, false) => "",
            };
            *description = description
                .replace("Prefer edit/patch for small changes.", replacement)
                .trim_end()
                .to_owned();
        }
        SHELL_TOOL if posix => {
            *description = description.replace("timeout_ms", "timeout");
        }
        SUBAGENT_TOOL => {
            *description = "Run a bounded child agent for a focused subtask and wait for its result. Pass prompt and optional subagent_type (e.g. worker, explorer, reviewer; primary-only agents must select a listed subagent_type).".to_owned();
        }
        _ => {}
    }
}

fn anthropic_wire_spec(
    canonical: &str,
    posix: bool,
) -> (&str, &'static [(&'static str, &'static str)]) {
    match canonical {
        READ_TOOL => ("Read", &[("path", "file_path")]),
        EDIT_TOOL => (
            "Edit",
            &[
                ("path", "file_path"),
                ("old_text", "old_string"),
                ("new_text", "new_string"),
            ],
        ),
        WRITE_TOOL => ("Write", &[("path", "file_path")]),
        GLOB_TOOL => ("Glob", &[]),
        GREP_TOOL => ("Grep", &[]),
        WEB_FETCH_TOOL => ("WebFetch", &[]),
        SUBAGENT_TOOL => (
            "Agent",
            &[("task", "prompt"), ("agent_type", "subagent_type")],
        ),
        SHELL_TOOL if posix => ("Bash", &[("timeout_ms", "timeout")]),
        other => (other, &[]),
    }
}
