//! Built-in ToolLens compilation (`canonical@1/@2`, `openai@1`, `openai-shell@1`,
//! `anthropic@1`, `google@1/@2`, and `muse@1`), policy-aware drop gating, and wire schema lowering.

mod antigravity;
mod lower;
use grapt_types::tool_lens::arguments::{google_v2_aliases, google_v2_spec};

use grapt_provider::ToolDefinition;
use grapt_types::tool_lens::{HostShell, LensId, LensPin, LensVersion, SchemaDialect, WireCaps};
use lower::{
    anthropic_wire_spec, google_wire_spec, inject_nullable_subagent_type,
    lower_anthropic_description, lower_gemini_schema, lower_google_description,
    lower_muse_description, lower_schema_property_names,
};

use super::{
    LensVocabulary, ToolLensError, APPLY_PATCH_TOOL, ASYNC_SUBAGENT_TOOLS, EDIT_TOOL,
    EXEC_COMMAND_TOOL, GLOB_TOOL, GREP_TOOL, LIST_TOOL, OPENAI_SHELL_ONLY_POSIX_DROPS, PATCH_TOOL,
    READ_TOOL, RETIRED_CANONICAL_TOOLS, SHELL_TOOL, SPAWN_AGENT_TOOL, SUBAGENT_TOOL,
    VIEW_IMAGE_TOOL, WEB_FETCH_TOOL, WRITE_STDIN_TOOL, WRITE_TOOL,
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
    pub allow_write_stdin: bool,
    pub allow_shell_read: bool,
    pub allow_multimodal_read: bool,
    pub allow_subagent: bool,
    /// The Session moved here from a lens that starts background terminals or
    /// async subagents, so the tools controlling them stay offered.
    pub keep_background: bool,
    /// The current turn can be woken when its command finishes.
    pub shell_continuation: bool,
    pub plan_mode: bool,
}

impl LensDropPolicy {
    /// Whether a lens with a one-shot shell drops the terminal tool `name`.
    /// `exec_command` goes where the shell covers execution, in Plan mode, or
    /// when it is withheld; `write_stdin` goes with it unless a terminal an
    /// earlier lens started may still need polling, input or stopping.
    fn drops_terminal(&self, name: &str) -> bool {
        let usable = !self.plan_mode && self.allow_exec_command;
        match name {
            EXEC_COMMAND_TOOL => !usable || self.allow_shell,
            WRITE_STDIN_TOOL => {
                !usable || !self.allow_write_stdin || (self.allow_shell && !self.keep_background)
            }
            _ => false,
        }
    }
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
            allow_write_stdin: true,
            allow_shell_read: true,
            allow_multimodal_read: true,
            allow_subagent: true,
            keep_background: false,
            shell_continuation: true,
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
        if !pin.is_executable_pin() {
            return Err(ToolLensError::UnavailableLens { id: pin.id });
        }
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
            LensId::Google => Self::compile_google_with_policy(pin, caps, definitions, policy),
            LensId::Muse => Self::compile_muse_with_policy(pin.host, caps, definitions, policy),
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
        let has_apply_patch = definitions.iter().any(|tool| tool.name == APPLY_PATCH_TOOL);
        let has_shell = definitions.iter().any(|tool| tool.name == SHELL_TOOL);
        let has_exec = definitions
            .iter()
            .any(|tool| tool.name == EXEC_COMMAND_TOOL);
        let has_write_stdin = definitions.iter().any(|tool| tool.name == WRITE_STDIN_TOOL);
        let use_freeform_patch =
            caps.freeform_text_tools && policy.allow_apply_patch && has_apply_patch;
        // Require BOTH halves of the persistent terminal pair (`exec_command`
        // AND `write_stdin`) to be present and allowed before dropping `shell`.
        let has_terminal_pair =
            has_exec && has_write_stdin && policy.allow_exec_command && policy.allow_write_stdin;
        let drop_shell =
            !caps.ephemeral && host == HostShell::PosixSh && !policy.plan_mode && has_terminal_pair;
        let has_posix_read_shell = if caps.ephemeral {
            has_shell && policy.allow_shell
        } else {
            has_terminal_pair
        };
        let drop_posix_read_tools = shell_only_posix
            && host == HostShell::PosixSh
            && !policy.plan_mode
            && policy.allow_shell_read
            && has_posix_read_shell;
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
            if policy.plan_mode && matches!(name, EXEC_COMMAND_TOOL | WRITE_STDIN_TOOL) {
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
    ///   and `timeout` on POSIX `Bash`, passed through exactly as sent).
    /// - Drops redundant `patch`/`apply_patch`, `exec_command`/`write_stdin`,
    ///   `view_image`, and async subagent tools only when their replacements are
    ///   permitted by policy/mode. `keep_background` keeps the ones that
    ///   control work already running, never the ones that start more.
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
        let keep_async_control = policy.keep_background && !policy.plan_mode;
        let drop_async_subagents = has_subagent || policy.plan_mode;
        // Require BOTH edit + write AND shell (for delete/rename) before dropping
        // patch tools in Implement mode; Plan mode always omits patch tools.
        let drop_patch_tools = policy.plan_mode || (policy.allow_edit_write && policy.allow_shell);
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
            if policy.drops_terminal(name) {
                return false;
            }
            if drop_view_image && name == VIEW_IMAGE_TOOL {
                return false;
            }
            if drop_async_subagents
                && ASYNC_SUBAGENT_TOOLS.contains(&name)
                && (name == SPAWN_AGENT_TOOL || !keep_async_control)
            {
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
            if policy.drops_terminal(name) {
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
            .with_reserved_builtins(all_builtin_names);

        Ok(Self {
            pin: LensPin::new(LensId::Muse, LensVersion::V1, host),
            vocabulary,
            definitions,
        })
    }

    /// Both Google versions share policy gating. Keep the original Gemini
    /// CLI table and description lowering frozen for historical pins.
    fn compile_google_with_policy(
        pin: LensPin,
        caps: &WireCaps,
        mut definitions: Vec<ToolDefinition>,
        policy: LensDropPolicy,
    ) -> Result<Self, ToolLensError> {
        let all_builtin_names: Vec<String> = definitions.iter().map(|d| d.name.clone()).collect();
        let posix = pin.host == HostShell::PosixSh;
        let agy = pin.version == LensVersion::V2;
        let background = policy.shell_continuation && !caps.ephemeral && !policy.plan_mode;
        let drop_patch_tools = policy.plan_mode || (policy.allow_edit_write && policy.allow_shell);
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
            if policy.drops_terminal(name) {
                return false;
            }
            if drop_view_image && name == VIEW_IMAGE_TOOL {
                return false;
            }
            true
        });

        let has_edit = policy.allow_edit_write && definitions.iter().any(|d| d.name == EDIT_TOOL);
        let has_patch = definitions.iter().any(|d| d.name == PATCH_TOOL);
        let strip_gemini_meta = caps.schema_dialect == SchemaDialect::GeminiOpenApi;
        let mut pairs = Vec::with_capacity(definitions.len());
        let mut param_renames_by_tool: Vec<(String, &'static [(&'static str, &'static str)])> =
            Vec::new();
        for def in &mut definitions {
            let canonical = def.name.clone();
            let (wire_name, param_renames) = if agy {
                google_v2_spec(&canonical, posix, background)
            } else {
                google_wire_spec(&canonical, posix)
            };
            def.name = wire_name.to_owned();
            if !param_renames.is_empty() {
                def.input_schema = lower_schema_property_names(&def.input_schema, param_renames);
                param_renames_by_tool.push((canonical.clone(), param_renames));
            }
            if agy {
                antigravity::specialize(def, &canonical, posix, background);
            }
            if strip_gemini_meta {
                def.input_schema = lower_gemini_schema(&def.input_schema);
            }
            if let Some(description) = def.description.as_mut().filter(|_| !agy) {
                lower_google_description(&canonical, has_edit, has_patch, description);
            }
            pairs.push((canonical, def.name.clone()));
        }

        let mut vocabulary = LensVocabulary::from_pairs(pairs)?
            .with_closed(true)
            .with_reserved_builtins(all_builtin_names);
        for (canonical, renames) in param_renames_by_tool {
            vocabulary = vocabulary.with_tool_param_renames(&canonical, renames);
        }

        if agy {
            for tool in vocabulary.canonical_to_wire.keys() {
                if tool == SHELL_TOOL && !posix {
                    continue;
                }
                for &(canonical, alias) in google_v2_aliases(tool) {
                    vocabulary
                        .param_wire_to_canonical
                        .entry(tool.clone())
                        .or_default()
                        .insert(alias.to_owned(), canonical.to_owned());
                }
            }
        }
        Ok(Self {
            pin,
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

/// On a host change, compare the frozen outbound field table to the active
/// one. Decode-only recovery aliases do not change the advertised contract.
pub(super) fn compatible_parameters(pin: LensPin, tool: &str, active: &LensVocabulary) -> bool {
    let posix = pin.host == HostShell::PosixSh;
    let expected: grapt_types::tool_lens::arguments::Parameters = match pin.id {
        LensId::Google if pin.version == LensVersion::V2 => google_v2_spec(tool, posix, true).1,
        LensId::Google => google_wire_spec(tool, posix).1,
        LensId::Anthropic => anthropic_wire_spec(tool, posix).1,
        LensId::Canonical | LensId::OpenAi | LensId::OpenAiShell | LensId::Muse => &[],
    };
    active.mapped_canonical_params(tool).count() == expected.len()
        && expected
            .iter()
            .all(|&(name, wire)| active.wire_param_for(tool, name) == wire)
}

/// A historical call may have used either host shell. Only the POSIX
/// dialect adds spellings beyond the identity names for shell parameters.
pub(crate) fn diagnostic_spellings(
    canonical: &str,
) -> [(&str, &'static [(&'static str, &'static str)]); 4] {
    [
        (canonical, &[]),
        anthropic_wire_spec(canonical, true),
        google_wire_spec(canonical, true),
        google_v2_spec(canonical, true, true),
    ]
}
