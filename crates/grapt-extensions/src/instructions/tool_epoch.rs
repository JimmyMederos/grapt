//! SC-CACHE-02: tool definitions share the existing durable context epoch.
//! Only model-visible descriptions are retained here, never launch identities,
//! connections or permission grants. Dispatch always uses the live snapshot.

use grapt_provider::{ToolDefinition, ToolInputFormat};
use grapt_session::instruction::{InstructionValue, SourceObservation};
use serde::{Deserialize, Serialize};

use super::InstructionsError;

pub const FROZEN: &str = "core/mcp-tool-epoch";
pub(super) const CURRENT: &str = "core/mcp-tools";
/// Unlike other MCP membership, the direct StateEngine definitions move
/// with their instruction. An empty list pins absence as well.
pub const STATEENGINE: &str = "core/stateengine-tools";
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
    /// None for an older open epoch whose header predates the separate source.
    pub stateengine: Option<Vec<ToolDefinition>>,
    /// Pending replacement for pre-commit sizing only, never dispatch.
    pub next_stateengine: Option<Vec<ToolDefinition>>,
    /// Which built-in tools it advertises; unread until a refresh reads it.
    pub epoch: super::BuiltinEpoch,
    /// Pinned ToolLens epoch for this Session; derived from `epoch` when absent.
    pub lens: super::LensEpoch,
}

impl SessionTools {
    pub(super) fn frozen(frozen: Option<Vec<ToolDefinition>>) -> Self {
        Self {
            frozen,
            stateengine: None,
            next_stateengine: None,
            epoch: super::BuiltinEpoch::Unreadable,
            lens: super::LensEpoch::Unreadable,
        }
    }
}

/// Records that shape the request itself, never shown as instructions.
pub(super) fn metadata(key: &str) -> bool {
    matches!(
        key,
        FROZEN
            | CURRENT
            | STATEENGINE
            | super::builtin_epoch::KEY
            | super::lens_epoch::KEY
            | grapt_session::instruction::PREFIX_LAYOUT_KEY
    )
}

/// Encode and bound the entire catalog before entering the journal writer.
/// A separate, epoch-pinned header keeps the Atlas definitions and guidance
/// together while ordinary MCP servers can still change membership.
#[derive(Debug)]
pub struct Catalog {
    ordinary: InstructionValue,
    direct: InstructionValue,
    pub failed: bool,
}

impl Catalog {
    pub fn new(
        tools: &[ToolDefinition],
        failed: bool,
        stateengine: &super::StateEngine,
    ) -> Result<Self, InstructionsError> {
        if tools.len() > MAX_TOOLS {
            return Err(InstructionsError::ToolEpochCountBound);
        }
        let (direct, ordinary): (Vec<_>, Vec<_>) = tools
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
            .partition(|tool| stateengine.tools.contains(&tool.name));
        let ordinary = serde_json::to_value(ordinary)?;
        let direct = serde_json::to_value(direct)?;
        let extra = if stateengine.tools.is_empty() {
            0
        } else {
            direct.to_string().len()
        };
        if ordinary.to_string().len() + extra > MAX_BYTES {
            return Err(InstructionsError::ToolEpochSizeBound);
        }
        Ok(Self {
            ordinary: InstructionValue::Structured(ordinary),
            direct: InstructionValue::Structured(direct),
            failed,
        })
    }

    pub fn observations(
        self,
        prior: Option<&grapt_session::instruction::RecordedValue>,
        frozen: Option<&grapt_session::instruction::RecordedValue>,
        changes_prefix: bool,
    ) -> Result<Vec<SourceObservation>, InstructionsError> {
        let pinned = |key, value| {
            if changes_prefix {
                SourceObservation::Available { key, value }
            } else {
                SourceObservation::AvailableAtEpochStart { key, value }
            }
        };
        let mut result = vec![pinned(super::key(STATEENGINE)?, self.direct)];
        // An older open Session held StateEngine in its ordinary header.
        // Move it out of both records atomically at the next prefix change.
        let upgrading = matches!(
            prior,
            Some(grapt_session::instruction::RecordedValue::Absent)
        );
        // A legacy header still carries the old schemas. Keep publishing
        // ordinary schema updates until both records migrate at the boundary.
        let legacy_header = matches!(
            frozen,
            Some(grapt_session::instruction::RecordedValue::Present(_))
        );
        for (name, value) in [(FROZEN, self.ordinary.clone()), (CURRENT, self.ordinary)] {
            let key = super::key(name)?;
            result.push(match (upgrading, self.failed) {
                (true, true) if changes_prefix => SourceObservation::Removed { key },
                (true, true) => SourceObservation::RemovedAtEpochStart { key },
                (true, false) if name == CURRENT && legacy_header => {
                    SourceObservation::Available { key, value }
                }
                (true, false) => pinned(key, value),
                (false, true) => SourceObservation::Unavailable { key },
                (false, false) if name == FROZEN => SourceObservation::AvailableOnce { key, value },
                (false, false) => SourceObservation::Available { key, value },
            });
        }
        Ok(result)
    }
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
        "MCP catalog update. Use the tools offered in this request with the live \
         MCP schemas below. Separately pinned tools are unchanged.\n{value}"
    )
}
