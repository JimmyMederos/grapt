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

/// Post-compile replacement exclusions discovered after eligibility or
/// context-hook filtering so reduced lenses never strand the model without
/// a working edit or shell path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ExcludedReplacements {
    pub(crate) apply_patch: bool,
    pub(crate) exec_command: bool,
    pub(crate) write_stdin: bool,
}

impl ExcludedReplacements {
    pub(crate) const fn any(self) -> bool {
        self.apply_patch || self.exec_command || self.write_stdin
    }

    pub(crate) const fn union(self, other: Self) -> Self {
        Self {
            apply_patch: self.apply_patch || other.apply_patch,
            exec_command: self.exec_command || other.exec_command,
            write_stdin: self.write_stdin || other.write_stdin,
        }
    }

    fn apply(self, policy: &mut grapt_engine::tool_lens::LensDropPolicy, ephemeral: bool) {
        if self.apply_patch {
            policy.allow_apply_patch = false;
        }
        if self.exec_command {
            policy.allow_exec_command = false;
        }
        if self.write_stdin {
            policy.allow_write_stdin = false;
        }
        if !ephemeral && (self.exec_command || self.write_stdin) {
            policy.allow_shell_read = false;
        }
    }
}

/// Per-session compile flags for [`compile_session_lens`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct SessionLensOptions {
    pub(crate) ephemeral: bool,
    pub(crate) keep_background: bool,
    pub(crate) shell_continuation: bool,
    pub(crate) excluded: ExcludedReplacements,
}

#[cfg(test)]
pub(crate) fn compile_builtin_lens_for_pin(
    pin: grapt_types::tool_lens::LensPin,
    family: ProtocolFamily,
    ephemeral: bool,
    policy: Option<&crate::permission_preset::ResolvedPolicy>,
) -> Result<CompiledLens, ToolLensError> {
    compile_session_lens(
        pin,
        family,
        policy,
        SessionLensOptions {
            ephemeral,
            keep_background: false,
            shell_continuation: !ephemeral,
            excluded: ExcludedReplacements::default(),
        },
    )
}

/// Compile any executable [`LensPin`] for `family`, checking policy/agent/mode
/// availability so reduced lenses never drop a canonical tool when its
/// replacement is unavailable under the active policy, agent, or Plan mode.
/// `keep_background` keeps the tools that control work an earlier lens of the
/// Session could have left running.
pub(crate) fn compile_session_lens(
    pin: grapt_types::tool_lens::LensPin,
    family: ProtocolFamily,
    policy: Option<&crate::permission_preset::ResolvedPolicy>,
    options: SessionLensOptions,
) -> Result<CompiledLens, ToolLensError> {
    let caps = wire_capabilities(
        family,
        true,
        false,
        false,
        options.ephemeral,
        !options.ephemeral,
    );
    let mut builtins = super::definitions();
    if options.ephemeral {
        builtins.retain(|tool| super::ephemeral::ensure_supported(&tool.name).is_ok());
    }
    let mut drop_policy = grapt_engine::tool_lens::LensDropPolicy {
        keep_background: options.keep_background,
        shell_continuation: options.shell_continuation,
        ..lens_drop_policy(policy, options.ephemeral, &builtins)
    };
    options.excluded.apply(&mut drop_policy, options.ephemeral);
    Ok(
        CompiledLens::compile_with_policy(pin, &caps, builtins, drop_policy)?
            .with_reserved_builtins(super::catalog::BUILTIN_TOOL_NAMES.iter().copied()),
    )
}

/// Whether `policy` permits `canonical` under the active agent allowlist,
/// permission layers, and Plan mode. Shared by lens compilation and post-hook
/// fallback restoration so restored built-ins can never bypass policy or mode.
pub(crate) fn policy_permits_builtin(
    policy: &crate::permission_preset::ResolvedPolicy,
    canonical: &str,
) -> bool {
    let plan_mode = policy.mode == grapt_types::SessionMode::Plan;
    policy.permits_agent_tool(canonical)
        && !policy.withholds(canonical)
        && (!plan_mode || super::plan_mode::allows_tool(canonical))
}

fn lens_drop_policy(
    policy: Option<&crate::permission_preset::ResolvedPolicy>,
    ephemeral: bool,
    builtins: &[grapt_provider::ToolDefinition],
) -> grapt_engine::tool_lens::LensDropPolicy {
    let plan_mode = policy.is_some_and(|p| p.mode == grapt_types::SessionMode::Plan);
    let available = |tool: &str| {
        builtins.iter().any(|d| d.name == tool)
            && policy.is_none_or(|p| policy_permits_builtin(p, tool))
    };
    let allow_shell = available(super::SHELL_TOOL);
    let allow_exec_command = available(super::EXEC_COMMAND);
    let allow_write_stdin = available(super::WRITE_STDIN);
    let allow_shell_read = if ephemeral {
        allow_shell
    } else {
        allow_exec_command && allow_write_stdin
    };
    grapt_engine::tool_lens::LensDropPolicy {
        allow_apply_patch: available(super::APPLY_PATCH_TOOL),
        allow_edit_write: available(super::EDIT_TOOL) && available(super::WRITE_TOOL),
        allow_shell,
        allow_exec_command,
        allow_write_stdin,
        allow_shell_read,
        allow_multimodal_read: available(super::READ_TOOL),
        allow_subagent: available(super::SUBAGENT_TOOL),
        keep_background: false,
        shell_continuation: !ephemeral,
        plan_mode,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_permission::preset::Preset;
    use grapt_provider::ToolDefinition;
    use grapt_types::{
        tool_lens::{LensId, LensPin},
        SessionMode,
    };
    use sha2::{Digest, Sha256};

    fn definition<'a>(
        lens: &'a CompiledLens,
        name: &'static str,
    ) -> Result<&'a ToolDefinition, &'static str> {
        lens.definitions()
            .iter()
            .find(|d| d.name == name)
            .ok_or(name)
    }

    fn names(lens: &CompiledLens) -> Vec<&str> {
        lens.definitions().iter().map(|d| d.name.as_str()).collect()
    }

    /// Preserve historical selection and all unrelated catalog bytes. Only
    /// current function-only routes replace operations with JSON text input.
    fn expected_catalog(
        family: ProtocolFamily,
        retire_legacy: bool,
        ephemeral: bool,
    ) -> Vec<grapt_provider::ToolDefinition> {
        let native = matches!(
            family,
            ProtocolFamily::OpenAiResponses | ProtocolFamily::ChatGptCodex
        );
        let withheld = if native || retire_legacy {
            "patch"
        } else {
            "apply_patch"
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
        if !native && retire_legacy {
            for def in tools.iter_mut().filter(|def| def.name == "apply_patch") {
                def.input_format = grapt_provider::ToolInputFormat::Json;
                def.description
                    .get_or_insert_default()
                    .insert_str(0, "Pass the patch text in the input field. ");
            }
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
    fn canonical_catalog_matches_expected_bytes_for_every_family_and_mode() -> Result<(), String> {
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
                let expected = expected_catalog(family, retire_legacy, ephemeral);
                let compiled = compile_builtin_lens(family, retire_legacy, ephemeral)
                    .map_err(|error| error.to_string())?;
                assert_eq!(
                    compiled.definitions(),
                    expected.as_slice(),
                    "ToolLens definitions diverged from expected selection for {family:?} (retire_legacy={retire_legacy}, ephemeral={ephemeral})"
                );
                assert_eq!(
                    digest_definitions(compiled.definitions()),
                    digest_definitions(&expected),
                    "ToolLens wire bytes diverged from expected selection for {family:?}"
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
    fn terminal_lenses_preserve_return_on_output() -> Result<(), Box<dyn std::error::Error>> {
        use grapt_types::tool_lens::{LensId, LensPin};
        let stdin = crate::tools::definitions()
            .into_iter()
            .find(|tool| tool.name == "write_stdin")
            .ok_or("missing write_stdin")?;
        let schema: serde_json::Value = serde_json::from_str(&stdin.input_schema)?;
        assert_eq!(schema["properties"]["return_on_output"]["type"], "boolean");
        for (id, version) in [
            (LensId::Canonical, LensVersion::V2),
            (LensId::OpenAi, LensVersion::V1),
            (LensId::OpenAiShell, LensVersion::V1),
        ] {
            let pin = LensPin::new(id, version, HostShell::PosixSh);
            let lens =
                compile_builtin_lens_for_pin(pin, ProtocolFamily::OpenAiResponses, false, None)?;
            assert!(lens.definitions().contains(&stdin), "{pin}");
        }
        Ok(())
    }

    fn test_pol(
        preset: grapt_permission::preset::Preset,
        mode: grapt_types::SessionMode,
    ) -> crate::permission_preset::ResolvedPolicy {
        crate::permission_preset::ResolvedPolicy::for_test(
            preset,
            mode,
            grapt_permission::preset::ShellContainment::Contained,
        )
    }

    fn compiled_names(
        pin: grapt_types::tool_lens::LensPin,
        proto: ProtocolFamily,
        eph: bool,
        pol: Option<&crate::permission_preset::ResolvedPolicy>,
    ) -> Result<Vec<String>, String> {
        let c = compile_builtin_lens_for_pin(pin, proto, eph, pol).map_err(|e| e.to_string())?;
        Ok(c.definitions().iter().map(|d| d.name.clone()).collect())
    }

    #[test]
    fn openai_lenses_never_blind_plan_mode_readonly_presets_or_restricted_agents(
    ) -> Result<(), String> {
        let (pin_o, pin_s) = (
            LensPin::new(LensId::OpenAi, LensVersion::V1, HostShell::PosixSh),
            LensPin::new(LensId::OpenAiShell, LensVersion::V1, HostShell::PosixSh),
        );
        let plan = test_pol(Preset::Maintainer, SessionMode::Plan);
        for pin in [pin_o, pin_s] {
            let names = compiled_names(pin, ProtocolFamily::OpenAiResponses, false, Some(&plan))?;
            assert!(
                names.iter().any(|n| n == "read")
                    && names.iter().any(|n| n == "shell")
                    && !names.iter().any(|n| n == "exec_command"),
                "{pin}: {names:?}"
            );
        }
        for preset in [Preset::Author, Preset::Inspect] {
            let pol = test_pol(preset, SessionMode::Implement);
            let names = compiled_names(pin_s, ProtocolFamily::OpenAiResponses, false, Some(&pol))?;
            assert!(
                ["read", "glob", "grep"]
                    .iter()
                    .all(|k| names.iter().any(|n| n == k)),
                "{preset:?}: {names:?}"
            );
        }
        let restricted = test_pol(Preset::Maintainer, SessionMode::Implement)
            .with_agent_tools(&["read", "edit", "shell"]);
        let names = compiled_names(
            pin_o,
            ProtocolFamily::OpenAiResponses,
            false,
            Some(&restricted),
        )?;
        assert!(
            ["read", "edit", "shell"]
                .iter()
                .all(|k| names.iter().any(|n| n == k))
                && !names.iter().any(|n| n == "apply_patch"),
            "{names:?}"
        );
        // Terminal-pair guard: withholding either half retains `shell` (and read tools on openai-shell@1).
        for (allow, expect_shell) in [
            (&["read", "apply_patch", "exec_command", "shell"][..], true),
            (&["read", "apply_patch", "write_stdin", "shell"][..], true),
            (
                &[
                    "read",
                    "apply_patch",
                    "exec_command",
                    "write_stdin",
                    "shell",
                ][..],
                false,
            ),
        ] {
            let pol = test_pol(Preset::Maintainer, SessionMode::Implement).with_agent_tools(allow);
            for pin in [pin_o, pin_s] {
                let ns = compiled_names(pin, ProtocolFamily::OpenAiResponses, false, Some(&pol))?;
                assert_eq!(
                    ns.iter().any(|n| n == "shell"),
                    expect_shell,
                    "{pin} {allow:?} -> {ns:?}"
                );
                if pin == pin_s && expect_shell {
                    assert!(ns.iter().any(|n| n == "read"), "{allow:?} -> {ns:?}");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn muse_lens_respects_plan_mode_and_patch_only_agents() -> Result<(), String> {
        let pin = LensPin::new(LensId::Muse, LensVersion::V1, HostShell::PosixSh);
        let plan = test_pol(Preset::Maintainer, SessionMode::Plan);
        let pn = compiled_names(pin, ProtocolFamily::OpenAiCompatible, false, Some(&plan))?;
        assert!(
            pn.iter().any(|n| n == "read")
                && pn.iter().any(|n| n == "shell")
                && !pn.iter().any(|n| n == "exec_command" || n == "patch"),
            "{pn:?}"
        );
        let author = test_pol(Preset::Author, SessionMode::Implement);
        let an = compiled_names(pin, ProtocolFamily::OpenAiCompatible, false, Some(&author))?;
        assert!(
            an.iter().any(|n| n == "apply_patch") && !an.iter().any(|n| n == "write_stdin"),
            "{an:?}"
        );
        for (allow, want) in [
            (&["read", "patch", "shell"][..], &["patch", "shell"][..]),
            (&["read", "exec_command"][..], &["exec_command"][..]),
            (&["view_image"][..], &["view_image"][..]),
        ] {
            let pol = test_pol(Preset::Maintainer, SessionMode::Implement).with_agent_tools(allow);
            let ns = compiled_names(pin, ProtocolFamily::OpenAiCompatible, false, Some(&pol))?;
            assert!(
                want.iter().all(|w| ns.iter().any(|n| n == w)),
                "{allow:?} -> {ns:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn shell_guidance_matches_the_background_controls() -> Result<(), Box<dyn std::error::Error>> {
        use ProtocolFamily::{AnthropicMessages, GoogleGemini, OpenAiResponses};
        for (pin, family, name, timeout) in [
            ("canonical@2+sh", OpenAiResponses, "shell", "timeout_ms"),
            ("anthropic@1+sh", AnthropicMessages, "Bash", "timeout"),
        ] {
            let lens = compile_builtin_lens_for_pin(pin.parse()?, family, false, None)?;
            let text = definition(&lens, name)?
                .description
                .as_deref()
                .ok_or(name)?;
            let limit = format!("{timeout}: 1..600000 (default 120000)");
            assert!(text.contains(&limit), "{text}");
            let (work, wait) = text
                .split_once("End your turn only when blocked")
                .ok_or(text)?;
            assert!(work.contains("run_in_background=true"), "{text}");
            assert!(work.contains("continue independent work"), "{text}");
            assert!(wait.contains("Completion wakes you. Never poll."), "{text}");
            assert!(wait.contains("Verify results before use"), "{text}");
        }
        let google = "google@2+sh".parse()?;
        for ephemeral in [false, true] {
            let lens = compile_builtin_lens_for_pin(google, GoogleGemini, ephemeral, None)?;
            let tool = definition(&lens, "run_command")?;
            let text = tool.description.as_deref().ok_or("description")?;
            assert!(!tool.input_schema.contains("run_in_background"));
            assert!(!text.contains("run_in_background"), "{text}");
            assert_eq!(text.contains("foreground"), ephemeral, "{text}");
        }
        Ok(())
    }

    #[test]
    fn google_v2_builtin_schemas() -> Result<(), Box<dyn std::error::Error>> {
        use serde_json::{json, Value};
        let pin = "google@2+sh".parse()?;
        let lens = compile_builtin_lens_for_pin(pin, ProtocolFamily::GoogleGemini, false, None)?;
        let schema = |name| -> Result<Value, Box<dyn std::error::Error>> {
            let def = definition(&lens, name)?;
            Ok(serde_json::from_str(&def.input_schema)?)
        };
        let read = schema("read_file")?;
        assert_eq!(read["required"], json!(["Path"]));
        assert_eq!(read["properties"].as_object().ok_or("fields")?.len(), 3);
        for (name, flag) in [("write_file", "Overwrite"), ("edit_file", "ReplaceAll")] {
            assert_eq!(schema(name)?["properties"][flag]["type"], "boolean");
        }
        let shell = schema("run_command")?;
        assert_eq!(shell["required"], json!(["CommandLine"]));
        let fields = &shell["properties"];
        assert_eq!(fields["toolSummary"]["type"], "string");
        assert_eq!(fields["WaitMsBeforeAsync"]["minimum"], 500);
        assert_eq!(fields["WaitMsBeforeAsync"]["maximum"], 600000);
        Ok(())
    }

    #[test]
    fn google_lens_respects_plan_mode_and_author_preset() -> Result<(), String> {
        let pin = LensPin::new(LensId::Google, LensVersion::V1, HostShell::PosixSh);
        let plan = test_pol(Preset::Maintainer, SessionMode::Plan);
        let pn = compiled_names(pin, ProtocolFamily::GoogleGemini, false, Some(&plan))?;
        assert!(
            pn.iter().any(|n| n == "read_file")
                && pn.iter().any(|n| n == "run_shell_command")
                && !pn.iter().any(|n| n == "exec_command" || n == "patch"),
            "{pn:?}"
        );
        let author = test_pol(Preset::Author, SessionMode::Implement);
        let g_auth =
            compile_builtin_lens_for_pin(pin, ProtocolFamily::GoogleGemini, false, Some(&author))
                .map_err(|e| e.to_string())?;
        let an = names(&g_auth);
        assert!(
            an.contains(&"apply_patch") && an.contains(&"replace") && !an.contains(&"write_stdin"),
            "{an:?}"
        );
        let inspect = test_pol(Preset::Inspect, SessionMode::Implement);
        let ins = compiled_names(pin, ProtocolFamily::GoogleGemini, false, Some(&inspect))?;
        assert!(
            ["read_file", "list_directory", "glob", "grep_search"]
                .iter()
                .all(|k| ins.iter().any(|n| n == k))
                && !ins
                    .iter()
                    .any(|n| n == "exec_command" || n == "write_stdin"),
            "{ins:?}"
        );
        let eph = compiled_names(pin, ProtocolFamily::GoogleGemini, true, None)?;
        assert!(
            eph.iter().any(|n| n == "run_shell_command")
                && !eph.iter().any(|n| n == "exec_command"),
            "{eph:?}"
        );
        for (allow, want) in [
            (&["read", "patch", "shell"][..], "patch"),
            (&["read", "exec_command"][..], "exec_command"),
            (&["view_image"][..], "view_image"),
        ] {
            let pol = test_pol(Preset::Maintainer, SessionMode::Implement).with_agent_tools(allow);
            let ns = compiled_names(pin, ProtocolFamily::GoogleGemini, false, Some(&pol))?;
            assert!(ns.iter().any(|n| n == want), "{allow:?} -> {ns:?}");
        }
        let wpol = test_pol(Preset::Maintainer, SessionMode::Implement)
            .with_agent_tools(&["read", "write", "patch"]);
        let gw =
            compile_builtin_lens_for_pin(pin, ProtocolFamily::GoogleGemini, false, Some(&wpol))
                .map_err(|e| e.to_string())?;
        let ps = &definition(&gw, "patch")?.input_schema;
        assert!(
            !ps.contains(r#""const""#)
                && !ps.contains(r#""oneOf""#)
                && ps.contains(r#""anyOf""#)
                && ps.contains(r#""enum":["create"]"#),
            "{ps}"
        );
        let kept: Vec<_> = gw
            .definitions()
            .iter()
            .filter(|d| !wpol.withholds(gw.vocabulary().canonical_for(&d.name).unwrap_or(&d.name)))
            .map(|d| d.name.as_str())
            .collect();
        assert!(
            kept.contains(&"write_file") && kept.contains(&"patch") && !kept.contains(&"replace"),
            "{kept:?}"
        );
        Ok(())
    }

    #[test]
    fn anthropic_lens_lowers_surface_and_honors_windows() -> Result<(), String> {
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
        let anth_names = names(&anth_sh);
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
        let cmd = compiled_names(pin_anth_cmd, ProtocolFamily::AnthropicMessages, false, None)?;
        assert!(cmd.iter().any(|n| n == "shell") && !cmd.iter().any(|n| n == "Bash"));
        let agent_def = definition(&anth_sh, "Agent")?;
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
        let can_sub = definition(&can_v1, crate::tools::SUBAGENT_TOOL)?;
        assert_eq!(
            can_sub.input_schema,
            r#"{"additionalProperties":false,"properties":{"task":{"minLength":1,"type":"string"}},"required":["task"],"type":"object"}"#
        );
        Ok(())
    }

    #[test]
    fn anthropic_lens_respects_plan_author_inspect_allowlists_and_spawn_deny() -> Result<(), String>
    {
        let pin = LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::PosixSh);
        let plan = test_pol(Preset::Maintainer, SessionMode::Plan);
        let pn = compiled_names(pin, ProtocolFamily::AnthropicMessages, false, Some(&plan))?;
        for bad in [
            "patch",
            "apply_patch",
            "Agent",
            "spawn_agent",
            "wait_agent",
            "exec_command",
            "write_stdin",
        ] {
            assert!(!pn.iter().any(|n| n == bad), "plan leaked {bad}: {pn:?}");
        }
        assert!(pn.iter().any(|n| n == "Read") && pn.iter().any(|n| n == "Bash"));
        let author = test_pol(Preset::Author, SessionMode::Implement);
        let an = compiled_names(pin, ProtocolFamily::AnthropicMessages, false, Some(&author))?;
        assert!(
            an.iter().any(|n| n == "apply_patch") && !an.iter().any(|n| n == "write_stdin"),
            "{an:?}"
        );
        let wp_pol = test_pol(Preset::Maintainer, SessionMode::Implement)
            .with_agent_tools(&["read", "write", "patch"]);
        let wp = compile_builtin_lens_for_pin(
            pin,
            ProtocolFamily::AnthropicMessages,
            false,
            Some(&wp_pol),
        )
        .map_err(|e| e.to_string())?;
        assert!(wp.definitions().iter().any(|d| d.name == "patch"));
        let wdesc = wp
            .definitions()
            .iter()
            .find(|d| d.name == "Write")
            .and_then(|d| d.description.as_deref())
            .unwrap_or_default();
        assert!(!wdesc.contains("Edit"), "{wdesc}");
        // After a move from a lens that starts them, running terminals and
        // subagents stay controllable; Plan mode still offers neither.
        for (policy, kept) in [(None, true), (Some(&plan), false)] {
            let moved = compile_session_lens(
                pin,
                ProtocolFamily::AnthropicMessages,
                policy,
                SessionLensOptions {
                    ephemeral: false,
                    keep_background: true,
                    shell_continuation: true,
                    excluded: ExcludedReplacements::default(),
                },
            )
            .map_err(|e| e.to_string())?;
            let offers = |name: &str| moved.definitions().iter().any(|d| d.name == name);
            assert_eq!((offers("write_stdin"), offers("wait_agent")), (kept, kept));
            assert!(!offers("exec_command") && !offers("spawn_agent"));
        }
        Ok(())
    }

    #[test]
    fn anthropic_lens_withholds_agent_when_spawn_agent_is_denied() -> Result<(), String> {
        use crate::permission_preset::ResolvedPolicy;
        let pin = LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::PosixSh);
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let val = grapt_config::decode(
            br#"{"permission":{"spawn_agent":"deny"}}"#,
            grapt_extensions::bounds().map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?
        .into_value();
        let deny_spawn = ResolvedPolicy::for_test_with_documents(
            Preset::Maintainer,
            SessionMode::Implement,
            &[grapt_extensions::CatalogDocument {
                source: "grapt.jsonc".into(),
                directory: dir.path().to_path_buf(),
                origin: grapt_plugin::PluginOrigin::UserGlobal,
                value: val,
            }],
        )
        .map_err(|e| e.to_string())?;
        assert!(
            deny_spawn.withholds(crate::tools::SUBAGENT_TOOL)
                && deny_spawn
                    .withholding_refusal(crate::tools::SUBAGENT_TOOL)
                    .is_some()
        );
        let no_agent = compiled_names(
            pin,
            ProtocolFamily::AnthropicMessages,
            false,
            Some(&deny_spawn),
        )?;
        assert!(!no_agent.iter().any(|n| n == "Agent"), "{no_agent:?}");
        let sub_only = test_pol(Preset::Maintainer, SessionMode::Implement)
            .with_agent_tools(&["read", "subagent"]);
        assert!(!sub_only.withholds(crate::tools::SUBAGENT_TOOL));
        let sub_anth = compiled_names(
            pin,
            ProtocolFamily::AnthropicMessages,
            false,
            Some(&sub_only),
        )?;
        assert!(sub_anth.iter().any(|n| n == "Agent"), "{sub_anth:?}");
        Ok(())
    }
}
