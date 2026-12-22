//! Select the advertised built-in tool surface through the compiled ToolLens
//! without changing dispatch or replay.
// Copyright 2025 OpenAI. Apache-2.0.
// Modified by Grapt: delegate built-in surface selection to `grapt_engine::tool_lens`.
// License and NOTICE are retained in licenses/openai-codex/.

use grapt_engine::tool_lens::{wire_capabilities, CompiledLens, ToolLensError};
use grapt_provider::ProtocolFamily;
#[cfg(test)]
use grapt_types::tool_lens::{HostShell, LensVersion};

/// Compile the active canonical ToolLens for `family`, filtering ephemeral-only
/// exclusions before building the vocabulary so it reflects offered built-ins.
#[cfg(test)]
pub(crate) fn compile_builtin_lens(
    family: ProtocolFamily,
    retire_legacy: bool,
    ephemeral: bool,
) -> Result<CompiledLens, ToolLensError> {
    let version = if retire_legacy {
        LensVersion::V2
    } else {
        LensVersion::V1
    };
    compile_builtin_lens_for_pin(
        grapt_types::tool_lens::LensPin::new(
            grapt_types::tool_lens::LensId::Canonical,
            version,
            HostShell::current_default(),
        ),
        family,
        ephemeral,
        None,
    )
}

/// Compile any executable [`LensPin`] for `family`, checking policy/agent/mode
/// availability so reduced lenses never drop a canonical tool when its
/// replacement is unavailable under the active policy, agent, or Plan mode.
pub(crate) fn compile_builtin_lens_for_pin(
    pin: grapt_types::tool_lens::LensPin,
    family: ProtocolFamily,
    ephemeral: bool,
    policy: Option<&crate::permission_preset::ResolvedPolicy>,
) -> Result<CompiledLens, ToolLensError> {
    let caps = wire_capabilities(family, true, false, false, ephemeral, !ephemeral);
    let mut builtins = super::definitions();
    if ephemeral {
        builtins.retain(|tool| super::ephemeral::ensure_supported(&tool.name).is_ok());
    }
    let drop_policy = lens_drop_policy(policy, ephemeral, &builtins);
    Ok(
        CompiledLens::compile_with_policy(pin, &caps, builtins, drop_policy)?
            .with_reserved_builtins(super::catalog::BUILTIN_TOOL_NAMES.iter().copied()),
    )
}

fn lens_drop_policy(
    policy: Option<&crate::permission_preset::ResolvedPolicy>,
    ephemeral: bool,
    builtins: &[grapt_provider::ToolDefinition],
) -> grapt_engine::tool_lens::LensDropPolicy {
    let plan_mode = policy.is_some_and(|p| p.mode == grapt_types::SessionMode::Plan);
    let available = |tool: &str| {
        builtins.iter().any(|d| d.name == tool)
            && policy.is_none_or(|p| {
                p.permits_agent_tool(tool)
                    && !p.withholds(tool)
                    && (!plan_mode || super::plan_mode::allows_tool(tool))
            })
    };
    let allow_shell = available(super::SHELL_TOOL);
    let allow_exec_command = available(super::EXEC_COMMAND);
    let allow_shell_read = if ephemeral {
        allow_shell
    } else {
        allow_exec_command
    };
    grapt_engine::tool_lens::LensDropPolicy {
        allow_apply_patch: available(super::APPLY_PATCH_TOOL),
        allow_edit_write: available(super::EDIT_TOOL) && available(super::WRITE_TOOL),
        allow_shell,
        allow_exec_command,
        allow_shell_read,
        allow_multimodal_read: available(super::READ_TOOL),
        allow_subagent: available(super::SUBAGENT_TOOL),
        plan_mode,
    }
}

/// Parse `GRAPT_TOOL_LENS`, failing loudly on unrecognized or not-yet-available
/// model-specific lens selections instead of silently falling back to canonical.
pub(crate) fn parse_tool_lens_env(
    raw: Option<&str>,
) -> Result<grapt_types::tool_lens::LensSelection, grapt_runtime::PlanRefusal> {
    use grapt_types::tool_lens::{LensSelection, TOOL_LENS_ENV};
    let Some(value) = raw else {
        return Ok(LensSelection::Auto);
    };
    let selection = value.parse::<LensSelection>().map_err(|_| {
        grapt_runtime::PlanRefusal::new(
            format!("{TOOL_LENS_ENV} must be auto, canonical, anthropic, muse, openai, or openai-shell; got `{value}`"),
            None,
        )
    })?;
    if !selection.is_available() {
        return Err(grapt_runtime::PlanRefusal::new(
            format!(
                "{TOOL_LENS_ENV}=`{value}` is not yet available; currently only `auto`, `canonical`, `anthropic`, `muse`, `openai`, and `openai-shell` are supported"
            ),
            None,
        ));
    }
    Ok(selection)
}

#[cfg(test)]
pub(crate) fn offered_definitions(
    family: ProtocolFamily,
    retire_legacy: bool,
) -> Vec<grapt_provider::ToolDefinition> {
    compile_builtin_lens(family, retire_legacy, false)
        .map_or_else(|_| Vec::new(), |compiled| compiled.definitions().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    /// Exact pre-PR (`b5870b42`) selection algorithm reproduced verbatim to
    /// verify zero behavioral or wire-byte drift across every ProtocolFamily
    /// and session mode (`legacy`, `current`, `ephemeral`).
    fn b5870b42_baseline(
        family: ProtocolFamily,
        retire_legacy: bool,
        ephemeral: bool,
    ) -> Vec<grapt_provider::ToolDefinition> {
        let withheld = match family {
            ProtocolFamily::OpenAiResponses | ProtocolFamily::ChatGptCodex => {
                crate::tools::PATCH_TOOL
            }
            ProtocolFamily::AnthropicMessages
            | ProtocolFamily::VertexAnthropic
            | ProtocolFamily::WatsonxChat
            | ProtocolFamily::OpenAiCompatible
            | ProtocolFamily::BedrockConverse
            | ProtocolFamily::GoogleGemini
            | ProtocolFamily::VertexGemini
            | ProtocolFamily::CohereChat => crate::tools::APPLY_PATCH_TOOL,
        };
        let retired: &[&str] = if retire_legacy || ephemeral {
            &[crate::tools::READ_LINES_TOOL, crate::tools::SUBAGENT_TOOL]
        } else {
            &[]
        };
        let mut tools = crate::tools::definitions();
        tools.retain(|tool| tool.name != withheld && !retired.contains(&tool.name.as_str()));
        if ephemeral {
            tools.retain(|tool| crate::tools::ephemeral::ensure_supported(&tool.name).is_ok());
        }
        tools
    }

    fn digest_definitions(defs: &[grapt_provider::ToolDefinition]) -> [u8; 32] {
        let mut hasher = Sha256::new();
        for def in defs {
            hasher.update(def.name.as_bytes());
            hasher.update([0]);
            if let Some(desc) = &def.description {
                hasher.update(desc.as_bytes());
            }
            hasher.update([0]);
            hasher.update(format!("{:?}", def.input_format).as_bytes());
            hasher.update([0]);
            hasher.update(def.input_schema.as_bytes());
            hasher.update([0]);
        }
        hasher.finalize().into()
    }

    #[test]
    fn canonical_tool_lens_matches_b5870b42_baseline_byte_for_byte_for_every_family_and_mode(
    ) -> Result<(), String> {
        let all_families = [
            ProtocolFamily::GoogleGemini,
            ProtocolFamily::CohereChat,
            ProtocolFamily::VertexGemini,
            ProtocolFamily::OpenAiResponses,
            ProtocolFamily::ChatGptCodex,
            ProtocolFamily::AnthropicMessages,
            ProtocolFamily::VertexAnthropic,
            ProtocolFamily::OpenAiCompatible,
            ProtocolFamily::BedrockConverse,
            ProtocolFamily::WatsonxChat,
        ];
        for family in all_families {
            for (retire_legacy, ephemeral) in [(false, false), (true, false), (true, true)] {
                let expected = b5870b42_baseline(family, retire_legacy, ephemeral);
                let compiled = compile_builtin_lens(family, retire_legacy, ephemeral)
                    .map_err(|error| error.to_string())?;
                assert_eq!(
                    compiled.definitions(),
                    expected.as_slice(),
                    "ToolLens definitions diverged from b5870b42 for {family:?} (retire_legacy={retire_legacy}, ephemeral={ephemeral})"
                );
                assert_eq!(
                    digest_definitions(compiled.definitions()),
                    digest_definitions(&expected),
                    "ToolLens wire bytes diverged from b5870b42 for {family:?}"
                );
                assert!(
                    !compiled.vocabulary().has_projected_renames(),
                    "canonical lens must never report projected renames"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn openai_lenses_never_blind_plan_mode_readonly_presets_or_restricted_agents(
    ) -> Result<(), String> {
        use crate::permission_preset::ResolvedPolicy;
        use grapt_permission::preset::{Preset, ShellContainment};
        use grapt_types::tool_lens::{LensId, LensPin};
        use grapt_types::SessionMode;

        let pin_shell = LensPin::new(LensId::OpenAiShell, LensVersion::V1, HostShell::PosixSh);
        let pin_openai = LensPin::new(LensId::OpenAi, LensVersion::V1, HostShell::PosixSh);

        // Plan mode keeps `read`/`glob`/`grep`/`list` and `shell` (for read-only git),
        // and drops `exec_command` which Plan mode dispatch refuses.
        let plan = ResolvedPolicy::for_test(
            Preset::Maintainer,
            SessionMode::Plan,
            ShellContainment::Contained,
        );
        for pin in [pin_openai, pin_shell] {
            let compiled = compile_builtin_lens_for_pin(
                pin,
                ProtocolFamily::OpenAiResponses,
                false,
                Some(&plan),
            )
            .map_err(|e| e.to_string())?;
            let names: Vec<_> = compiled
                .definitions()
                .iter()
                .map(|d| d.name.as_str())
                .collect();
            assert!(
                names.contains(&"read") && names.contains(&"shell"),
                "{pin}: {names:?}"
            );
            assert!(!names.contains(&"exec_command"), "{pin}: {names:?}");
        }

        // Author and Inspect presets withhold `exec_command`, so `openai-shell` retains `read`.
        for preset in [Preset::Author, Preset::Inspect] {
            let pol = ResolvedPolicy::for_test(
                preset,
                SessionMode::Implement,
                ShellContainment::Contained,
            );
            let compiled = compile_builtin_lens_for_pin(
                pin_shell,
                ProtocolFamily::OpenAiResponses,
                false,
                Some(&pol),
            )
            .map_err(|e| e.to_string())?;
            let names: Vec<_> = compiled
                .definitions()
                .iter()
                .map(|d| d.name.as_str())
                .collect();
            assert!(
                names.contains(&"read") && names.contains(&"glob") && names.contains(&"grep"),
                "{preset:?}: {names:?}"
            );
        }

        // Exact-name agent `["read", "edit", "shell"]` keeps `edit` and `shell` under `openai@1`.
        let restricted = ResolvedPolicy::for_test(
            Preset::Maintainer,
            SessionMode::Implement,
            ShellContainment::Contained,
        )
        .with_agent_tools(&["read", "edit", "shell"]);
        let compiled = compile_builtin_lens_for_pin(
            pin_openai,
            ProtocolFamily::OpenAiResponses,
            false,
            Some(&restricted),
        )
        .map_err(|e| e.to_string())?;
        let names: Vec<_> = compiled
            .definitions()
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert!(
            names.contains(&"read") && names.contains(&"edit") && names.contains(&"shell"),
            "{names:?}"
        );
        assert!(!names.contains(&"apply_patch"), "{names:?}");

        Ok(())
    }

    #[test]
    fn muse_lens_respects_plan_mode_and_patch_only_agents() -> Result<(), String> {
        use crate::permission_preset::ResolvedPolicy;
        use grapt_permission::preset::{Preset, ShellContainment};
        use grapt_types::tool_lens::{LensId, LensPin};
        use grapt_types::SessionMode;

        let pin = LensPin::new(LensId::Muse, LensVersion::V1, HostShell::PosixSh);
        let plan = ResolvedPolicy::for_test(
            Preset::Maintainer,
            SessionMode::Plan,
            ShellContainment::Contained,
        );
        let muse_plan =
            compile_builtin_lens_for_pin(pin, ProtocolFamily::OpenAiCompatible, false, Some(&plan))
                .map_err(|e| e.to_string())?;
        let plan_names: Vec<_> = muse_plan
            .definitions()
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert!(
            plan_names.contains(&"read") && plan_names.contains(&"shell"),
            "{plan_names:?}"
        );
        assert!(
            !plan_names.contains(&"exec_command") && !plan_names.contains(&"patch"),
            "{plan_names:?}"
        );

        let patch_only = ResolvedPolicy::for_test(
            Preset::Maintainer,
            SessionMode::Implement,
            ShellContainment::Contained,
        )
        .with_agent_tools(&["read", "patch", "shell"]);
        let muse_patch = compile_builtin_lens_for_pin(
            pin,
            ProtocolFamily::OpenAiCompatible,
            false,
            Some(&patch_only),
        )
        .map_err(|e| e.to_string())?;
        let patch_names: Vec<_> = muse_patch
            .definitions()
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert!(
            patch_names.contains(&"patch") && patch_names.contains(&"shell"),
            "{patch_names:?}"
        );

        let author = ResolvedPolicy::for_test(
            Preset::Author,
            SessionMode::Implement,
            ShellContainment::Contained,
        );
        let muse_author = compile_builtin_lens_for_pin(
            pin,
            ProtocolFamily::OpenAiCompatible,
            false,
            Some(&author),
        )
        .map_err(|e| e.to_string())?;
        let author_names: Vec<_> = muse_author
            .definitions()
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert!(
            author_names.contains(&"patch") && !author_names.contains(&"write_stdin"),
            "{author_names:?}"
        );

        for (allowed, expected) in [
            (&["read", "exec_command"][..], "exec_command"),
            (&["view_image"][..], "view_image"),
        ] {
            let restricted = ResolvedPolicy::for_test(
                Preset::Maintainer,
                SessionMode::Implement,
                ShellContainment::Contained,
            )
            .with_agent_tools(allowed);
            let compiled = compile_builtin_lens_for_pin(
                pin,
                ProtocolFamily::OpenAiCompatible,
                false,
                Some(&restricted),
            )
            .map_err(|e| e.to_string())?;
            assert!(
                compiled.definitions().iter().any(|d| d.name == expected),
                "{allowed:?} must retain {expected}"
            );
        }
        Ok(())
    }

    #[test]
    fn anthropic_lens_lowers_surface_and_honors_windows() -> Result<(), String> {
        use grapt_types::tool_lens::{LensId, LensPin};
        // anthropic@1+sh renames Read/Edit/Write/Glob/Grep/Bash/Agent and drops redundant tools,
        // while keeping Plan mode safe and honoring Windows +cmd (`shell`, never `Bash`).
        let pin_anth_sh = LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::PosixSh);
        let anth_sh = compile_builtin_lens_for_pin(
            pin_anth_sh,
            ProtocolFamily::AnthropicMessages,
            false,
            None,
        )
        .map_err(|e| e.to_string())?;
        let anth_names: Vec<_> = anth_sh
            .definitions()
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert!(
            ["Read", "Edit", "Write", "Glob", "Grep", "Bash", "Agent", "WebFetch"]
                .iter()
                .all(|n| anth_names.contains(n)),
            "{anth_names:?}"
        );
        assert!(
            [
                "patch",
                "apply_patch",
                "exec_command",
                "write_stdin",
                "view_image",
                "spawn_agent"
            ]
            .iter()
            .all(|n| !anth_names.contains(n)),
            "{anth_names:?}"
        );
        let pin_anth_cmd = LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::WindowsCmd);
        let anth_cmd = compile_builtin_lens_for_pin(
            pin_anth_cmd,
            ProtocolFamily::AnthropicMessages,
            false,
            None,
        )
        .map_err(|e| e.to_string())?;
        let anth_cmd_names: Vec<_> = anth_cmd
            .definitions()
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert!(anth_cmd_names.contains(&"shell") && !anth_cmd_names.contains(&"Bash"));
        let agent_def = anth_sh
            .definitions()
            .iter()
            .find(|d| d.name == "Agent")
            .ok_or("Agent definition missing")?;
        assert!(
            agent_def.input_schema.contains(r#""prompt""#)
                && agent_def.input_schema.contains(r#""subagent_type""#)
                && agent_def.input_schema.contains(r#""null""#),
            "Agent schema: {}",
            agent_def.input_schema
        );
        // Pin canonical@1 subagent schema verbatim so legacy prompt caches never drift.
        let can_v1 = compile_builtin_lens(ProtocolFamily::AnthropicMessages, false, false)
            .map_err(|e| e.to_string())?;
        let can_sub = can_v1
            .definitions()
            .iter()
            .find(|d| d.name == crate::tools::SUBAGENT_TOOL)
            .ok_or("canonical@1 subagent missing")?;
        assert_eq!(
            can_sub.input_schema,
            r#"{"additionalProperties":false,"properties":{"task":{"minLength":1,"type":"string"}},"required":["task"],"type":"object"}"#
        );
        Ok(())
    }

    #[test]
    fn anthropic_lens_respects_plan_author_inspect_allowlists_and_spawn_deny() -> Result<(), String>
    {
        use crate::permission_preset::ResolvedPolicy;
        use grapt_permission::preset::{Preset, ShellContainment};
        use grapt_types::tool_lens::{LensId, LensPin};
        use grapt_types::SessionMode;

        let pin = LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::PosixSh);
        let names = |c: &CompiledLens| -> Vec<String> {
            c.definitions().iter().map(|d| d.name.clone()).collect()
        };

        // Plan mode never re-exposes patch/apply_patch or async subagent tools.
        let plan = ResolvedPolicy::for_test(
            Preset::Maintainer,
            SessionMode::Plan,
            ShellContainment::Contained,
        );
        let plan_names = names(
            &compile_builtin_lens_for_pin(
                pin,
                ProtocolFamily::AnthropicMessages,
                false,
                Some(&plan),
            )
            .map_err(|e| e.to_string())?,
        );
        for forbidden in [
            "patch",
            "apply_patch",
            "Agent",
            "spawn_agent",
            "wait_agent",
            "exec_command",
            "write_stdin",
        ] {
            assert!(
                !plan_names.iter().any(|n| n == forbidden),
                "plan leaked {forbidden}: {plan_names:?}"
            );
        }
        assert!(plan_names.iter().any(|n| n == "Read") && plan_names.iter().any(|n| n == "Bash"));

        // Author preset (no shell) keeps patch (for delete/rename) and drops orphaned write_stdin.
        let author = ResolvedPolicy::for_test(
            Preset::Author,
            SessionMode::Implement,
            ShellContainment::Contained,
        );
        let author_names = names(
            &compile_builtin_lens_for_pin(
                pin,
                ProtocolFamily::AnthropicMessages,
                false,
                Some(&author),
            )
            .map_err(|e| e.to_string())?,
        );
        assert!(
            author_names.iter().any(|n| n == "patch"),
            "{author_names:?}"
        );
        assert!(
            !author_names.iter().any(|n| n == "write_stdin"),
            "{author_names:?}"
        );

        // Agent allowlisted for [read, write, patch] (no edit) keeps patch and never mentions Edit.
        let write_patch = ResolvedPolicy::for_test(
            Preset::Maintainer,
            SessionMode::Implement,
            ShellContainment::Contained,
        )
        .with_agent_tools(&["read", "write", "patch"]);
        let wp = compile_builtin_lens_for_pin(
            pin,
            ProtocolFamily::AnthropicMessages,
            false,
            Some(&write_patch),
        )
        .map_err(|e| e.to_string())?;
        assert!(wp.definitions().iter().any(|d| d.name == "patch"));
        let write_desc = wp
            .definitions()
            .iter()
            .find(|d| d.name == "Write")
            .and_then(|d| d.description.as_deref())
            .unwrap_or_default();
        assert!(
            !write_desc.contains("Edit"),
            "Write description leaked denied Edit: {write_desc}"
        );

        Ok(())
    }

    #[test]
    fn anthropic_lens_withholds_agent_when_spawn_agent_is_denied() -> Result<(), String> {
        use crate::permission_preset::ResolvedPolicy;
        use grapt_permission::preset::Preset;
        use grapt_types::tool_lens::{LensId, LensPin};
        use grapt_types::SessionMode;

        let pin = LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::PosixSh);
        let names = |c: &CompiledLens| -> Vec<String> {
            c.definitions().iter().map(|d| d.name.clone()).collect()
        };
        // Configured spawn_agent: deny withholds Agent (subagent).
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let deny_spawn = ResolvedPolicy::for_test_with_documents(
            Preset::Maintainer,
            SessionMode::Implement,
            &[grapt_extensions::CatalogDocument {
                source: "grapt.jsonc".into(),
                directory: dir.path().to_path_buf(),
                origin: grapt_plugin::PluginOrigin::UserGlobal,
                value: grapt_config::decode(
                    br#"{"permission":{"spawn_agent":"deny"}}"#,
                    grapt_extensions::bounds().map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?
                .into_value(),
            }],
        )
        .map_err(|e| e.to_string())?;
        assert!(deny_spawn.withholds(crate::tools::SUBAGENT_TOOL));
        assert!(deny_spawn
            .withholding_refusal(crate::tools::SUBAGENT_TOOL)
            .is_some());
        let no_agent = names(
            &compile_builtin_lens_for_pin(
                pin,
                ProtocolFamily::AnthropicMessages,
                false,
                Some(&deny_spawn),
            )
            .map_err(|e| e.to_string())?,
        );
        assert!(!no_agent.iter().any(|n| n == "Agent"), "{no_agent:?}");

        // Agent allowlist naming [read, subagent] (without spawn_agent) keeps Agent
        // on anthropic@1 and subagent on canonical@1.
        let sub_only = ResolvedPolicy::for_test(
            Preset::Maintainer,
            SessionMode::Implement,
            grapt_permission::preset::ShellContainment::Contained,
        )
        .with_agent_tools(&["read", "subagent"]);
        assert!(!sub_only.withholds(crate::tools::SUBAGENT_TOOL));
        let sub_anth = names(
            &compile_builtin_lens_for_pin(
                pin,
                ProtocolFamily::AnthropicMessages,
                false,
                Some(&sub_only),
            )
            .map_err(|e| e.to_string())?,
        );
        assert!(sub_anth.iter().any(|n| n == "Agent"), "{sub_anth:?}");
        Ok(())
    }
}
