//! SC-CACHE-02: tool definitions share the existing durable context epoch.
//! Only model-visible descriptions are retained here, never launch identities,
//! connections or permission grants. Dispatch always uses the live snapshot.

use grapt_provider::{ToolDefinition, ToolInputFormat};
use grapt_session::instruction::{InstructionValue, SourceObservation};
use serde::{Deserialize, Serialize};

use super::InstructionsError;

pub(super) const FROZEN: &str = "core/mcp-tool-epoch";
pub(super) const CURRENT: &str = "core/mcp-tools";
const MAX_BYTES: usize = 1024 * 1024;
// Matches the provider request ceiling; plugin generations remain live.
const MAX_TOOLS: usize = 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredTool {
    name: String,
    description: Option<String>,
    input_schema: String,
    grammar: Option<String>,
}

/// The tools a Session's records fix for its requests.
#[derive(Debug)]
pub struct SessionTools {
    /// The MCP catalog frozen into the Session's cached prefix, if any.
    pub frozen: Option<Vec<ToolDefinition>>,
    /// Which built-in tools it advertises; unread until a refresh reads it.
    pub epoch: super::BuiltinEpoch,
    /// Pinned ToolLens epoch for this Session; derived from `epoch` when absent.
    pub lens: super::LensEpoch,
}

impl SessionTools {
    pub(super) fn frozen(frozen: Option<Vec<ToolDefinition>>) -> Self {
        Self {
            frozen,
            epoch: super::BuiltinEpoch::Unreadable,
            lens: super::LensEpoch::Unreadable,
        }
    }
}

/// Tool records the request encodes itself, never shown as instructions.
pub(super) fn metadata(key: &str) -> bool {
    matches!(
        key,
        FROZEN | CURRENT | super::builtin_epoch::KEY | super::lens_epoch::KEY
    )
}

pub fn observations(
    tools: &[ToolDefinition],
    failed: bool,
) -> Result<Vec<SourceObservation>, InstructionsError> {
    if tools.len() > MAX_TOOLS {
        return Err(InstructionsError::ToolEpochCountBound);
    }
    let stored: Vec<_> = tools
        .iter()
        .map(|tool| StoredTool {
            name: tool.name.clone(),
            description: tool.description.clone(),
            input_schema: tool.input_schema.clone(),
            grammar: match &tool.input_format {
                ToolInputFormat::Json => None,
                ToolInputFormat::Text { grammar } => Some(grammar.clone()),
            },
        })
        .collect();
    let value = serde_json::to_value(stored)?;
    if value.to_string().len() > MAX_BYTES {
        return Err(InstructionsError::ToolEpochSizeBound);
    }
    Ok(vec![
        if failed {
            SourceObservation::Unavailable {
                key: super::key(FROZEN)?,
            }
        } else {
            SourceObservation::AvailableOnce {
                key: super::key(FROZEN)?,
                value: InstructionValue::Structured(value.clone()),
            }
        },
        if failed {
            SourceObservation::Unavailable {
                key: super::key(CURRENT)?,
            }
        } else {
            SourceObservation::Available {
                key: super::key(CURRENT)?,
                value: InstructionValue::Structured(value),
            }
        },
    ])
}

pub(super) fn decode(value: &str) -> Result<Vec<ToolDefinition>, InstructionsError> {
    if value.len() > MAX_BYTES {
        return Err(InstructionsError::StoredToolEpochSizeBound);
    }
    let tools: Vec<StoredTool> =
        serde_json::from_str(value).map_err(|_| InstructionsError::StoredToolEpochMalformed)?;
    if tools.len() > MAX_TOOLS {
        return Err(InstructionsError::StoredToolEpochCountBound);
    }
    Ok(tools
        .into_iter()
        .map(|tool| ToolDefinition {
            name: tool.name,
            description: tool.description,
            input_schema: tool.input_schema,
            input_format: match tool.grammar {
                Some(grammar) => ToolInputFormat::Text { grammar },
                None => ToolInputFormat::Json,
            },
        })
        .collect())
}

pub(super) fn update(value: &str) -> String {
    format!(
        "MCP catalog update. Use the tools offered in this request and the current \
         parameter schemas below. Tools absent from the current catalog are unavailable.\n{value}"
    )
}
