use serde::Deserialize;

use super::*;

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoryArguments {
    pub(crate) call: Option<NonEmptyString>,
    pub(crate) artifact: Option<NonEmptyString>,
    pub(crate) cursor: Option<u64>,
    pub(crate) offset: Option<u64>,
    pub(crate) limit: Option<u64>,
}

impl ToolArguments for HistoryArguments {
    const TOOL_NAME: &'static str = HISTORY_TOOL;

    fn provider_schema() -> String {
        // Flat object (no top-level oneOf/anyOf/allOf for Anthropic; nullable fields for strict mode).
        // Call or artifact selects output retrieval; cursor only pages listings.
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": [],
            "properties": {
                "call": { "type": ["string", "null"], "minLength": 1, "description": "Listed ID. Ignores cursor. Null when paging listings." },
                "artifact": { "type": ["string", "null"], "minLength": 1, "description": "Session-owned output artifact ID (art_...). Ignores cursor. Null when paging listings." },
                "cursor": { "type": ["integer", "null"], "minimum": 0, "description": "Ignored when call is present (or artifact). Null when fetching a call." },
                "offset": { "type": ["integer", "null"], "minimum": 0, "description": "Byte offset. Requires call or artifact. Null when listing." },
                "limit": { "type": ["integer", "null"], "minimum": 1, "maximum": grapt_engine::HISTORY_OUTPUT_PAGE_BYTES, "description": "Max bytes per page (1..=65536). Requires call or artifact. Null for default." }
            },
        })
        .to_string()
    }
}

pub(super) fn prepare(
    root: &Path,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, HistoryArgumentError> {
    let args: HistoryArguments = decode_tool_input(input)?;
    let has_target = args.call.is_some() || args.artifact.is_some();
    if !has_target && args.offset.is_some() {
        return Err(HistoryArgumentError::OffsetWithoutCall);
    }
    if !has_target && args.limit.is_some() {
        return Err(HistoryArgumentError::LimitWithoutTarget);
    }
    let cursor = (!has_target).then_some(args.cursor).flatten();
    let call = args
        .call
        .map(NonEmptyString::into_inner)
        .map(|raw| ToolCallId::new(raw).ok_or(HistoryArgumentError::InvalidCall))
        .transpose()?;
    let artifact = args
        .artifact
        .as_ref()
        .map(|raw| {
            grapt_types::ArtifactId::new(raw.as_str()).ok_or(HistoryArgumentError::InvalidArtifact)
        })
        .transpose()?;
    let limit = match args.limit {
        Some(value) if (1..=grapt_engine::HISTORY_OUTPUT_PAGE_BYTES as u64).contains(&value) => {
            Some(usize::try_from(value).map_err(|_| HistoryArgumentError::InvalidLimit)?)
        }
        Some(_) => return Err(HistoryArgumentError::InvalidLimit),
        None => None,
    };
    let resource = match (call.as_ref(), artifact.as_ref()) {
        (Some(call), Some(artifact)) => format!(
            "{} ({}) output at byte {}",
            call,
            artifact,
            args.offset.unwrap_or(0)
        ),
        (Some(call), None) => format!("{} output at byte {}", call, args.offset.unwrap_or(0)),
        (None, Some(artifact)) => {
            format!("{} output at byte {}", artifact, args.offset.unwrap_or(0))
        }
        (None, None) => format!("{} from cursor {}", HISTORY_TOOL, cursor.unwrap_or(0)),
    };
    let resolved = ResolvedCapability::new(
        EffectClass::ToolInvoke,
        None,
        FilesystemAuthority::new(Vec::new(), Vec::new(), protected_paths(root)),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    );
    Ok(PreparedEffect {
        capability: CapabilityId::derive(&resolved),
        target: EffectTarget::History {
            call,
            artifact,
            cursor,
            offset: args.offset,
            limit,
        },
        action: HISTORY_TOOL.to_owned(),
        resource,
    })
}

#[derive(Debug, thiserror::Error)]
pub(super) enum HistoryArgumentError {
    #[error("history offset requires a call identity")]
    OffsetWithoutCall,
    #[error("history limit requires a call or artifact identity")]
    LimitWithoutTarget,
    #[error("history call identity is invalid")]
    InvalidCall,
    #[error("history artifact identity is invalid")]
    InvalidArtifact,
    #[error("history limit must be between 1 and 65536 bytes")]
    InvalidLimit,
    #[error("{0}")]
    Input(#[from] ToolInputError),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_mode_null_fill_lists_from_the_first_page() -> Result<(), String> {
        let mut schema: serde_json::Value =
            serde_json::from_str(&HistoryArguments::provider_schema())
                .map_err(|error| error.to_string())?;
        for keyword in ["anyOf", "oneOf", "allOf"] {
            assert!(schema.get(keyword).is_none());
        }
        schema["required"] = serde_json::json!(["call", "artifact", "cursor", "offset", "limit"]);
        let value = serde_json::json!({"call":null,"artifact":null,"cursor":null,"offset":null,"limit":null});
        schema::validate(
            &schema.to_string(),
            &serde_json::to_vec(&value).map_err(|error| error.to_string())?,
        )?;
        let input = BoundedToolInput::new(value.to_string().into_bytes())
            .map_err(|error| error.to_string())?;
        let prepared = prepare(Path::new("."), &input).map_err(|error| error.to_string())?;
        assert!(
            matches!(
                prepared.target,
                EffectTarget::History {
                    call: None,
                    artifact: None,
                    cursor: None,
                    offset: None,
                    limit: None
                }
            ),
            "{value}"
        );
        let art_only =
            BoundedToolInput::new(br#"{"artifact":"art_123","offset":64,"limit":4096}"#.to_vec())
                .map_err(|e| e.to_string())?;
        let prepared = prepare(Path::new("."), &art_only).map_err(|e| e.to_string())?;
        assert!(matches!(
            prepared.target,
            EffectTarget::History {
                call: None,
                artifact: Some(ref id),
                cursor: None,
                offset: Some(64),
                limit: Some(4096),
            } if id.as_str() == "art_123"
        ));
        for bad in [
            r#"{"limit":1024}"#,
            r#"{"artifact":"../escape"}"#,
            r#"{"artifact":"art_123","limit":0}"#,
            r#"{"artifact":"art_123","limit":70000}"#,
        ] {
            let input =
                BoundedToolInput::new(bad.as_bytes().to_vec()).map_err(|e| e.to_string())?;
            assert!(prepare(Path::new("."), &input).is_err(), "{bad}");
        }
        Ok(())
    }
}
