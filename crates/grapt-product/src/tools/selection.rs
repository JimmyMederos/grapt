//! Select the advertised built-in tool surface through the compiled ToolLens
//! without changing dispatch or replay.
// Copyright 2025 OpenAI. Apache-2.0.
// Modified by Grapt: delegate built-in surface selection to `grapt_engine::tool_lens`.
// License and NOTICE are retained in licenses/openai-codex/.

use grapt_engine::tool_lens::{wire_capabilities, CompiledLens, ToolLensError};
use grapt_provider::ProtocolFamily;
use grapt_types::tool_lens::{HostShell, LensVersion};

/// Compile the active canonical ToolLens for `family`, filtering ephemeral-only
/// exclusions before building the vocabulary so it reflects offered built-ins.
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
    let caps = wire_capabilities(family, true, false, false, ephemeral, !ephemeral);
    let mut builtins = super::definitions();
    if ephemeral {
        builtins.retain(|tool| super::ephemeral::ensure_supported(&tool.name).is_ok());
    }
    CompiledLens::compile_canonical(version, HostShell::current_default(), &caps, builtins)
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
            format!("{TOOL_LENS_ENV} must be auto or canonical; got `{value}`"),
            None,
        )
    })?;
    if !selection.is_canonical_default() {
        return Err(grapt_runtime::PlanRefusal::new(
            format!(
                "{TOOL_LENS_ENV}=`{value}` is not yet available; currently only `auto` and `canonical` are supported"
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
}
