//! Schema and semantic differences from the canonical tools in Google v2.
use super::{ToolDefinition, EDIT_TOOL, READ_TOOL, SHELL_TOOL, WRITE_TOOL};
use serde_json::{json, Value};

pub(super) fn specialize(def: &mut ToolDefinition, tool: &str, posix: bool, background: bool) {
    let Ok(mut schema) = serde_json::from_str::<Value>(&def.input_schema) else {
        return;
    };
    let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) else {
        return;
    };
    let description = match tool {
        READ_TOOL => {
            properties.retain(|key, _| matches!(key.as_str(), "Path" | "StartLine" | "EndLine"));
            properties.insert("EndLine".into(), json!({"type":"integer","minimum":1,
                "description":"Inclusive last line. Request at most 2000 lines."}));
            "Read numbered UTF-8 text or a local image at Path. StartLine and EndLine are 1-based and inclusive. StartLine defaults to 1. Omit EndLine for a 400-line page (maximum 2000 lines). Pages end near 50 KB. For images pass only Path."
        }
        EDIT_TOOL => "Replace exact Target with Replacement in Path. Target must be unique unless ReplaceAll=true. Missing or ambiguous matches are refused.",
        WRITE_TOOL => {
            properties.insert("Overwrite".into(), json!({"type":"boolean",
                "description":"Default false. Set true to request replacement of an existing file, subject to fs.overwrite permission."}));
            "Write UTF-8 Content to Path. Creates up to 64 missing workspace directories. External parents must exist. Creates a new file unless Overwrite=true requests replacement with fs.overwrite permission. No symlinks or traversal."
        }
        SHELL_TOOL if !posix && !background => {
            properties.remove("run_in_background");
            "Run command in the foreground with empty stdin. timeout_ms is 1..600000 ms (default 120000). The command stops at the timeout."
        }
        SHELL_TOOL if posix => {
            properties.remove("msys_unconfined");
            properties.remove("run_in_background");
            if background {
                if let Some(wait) = properties.get_mut("WaitMsBeforeAsync") {
                    wait["minimum"] = 500.into();
                }
                "Run CommandLine in the workspace shell with empty stdin. Supply toolSummary for display. WaitMsBeforeAsync is 500..600000 ms (default 120000). After that the command continues in the background and wakes you when done. End your turn without polling."
            } else {
                "Run CommandLine in the foreground with empty stdin. Supply toolSummary for display. timeout_ms is 1..600000 ms (default 120000). The command stops at the timeout."
            }
        }
        _ => return,
    };
    let host = def
        .description
        .as_deref()
        .and_then(|text| text.split_once(" Host: "));
    def.description = Some(match host {
        Some((_, suffix)) if tool == SHELL_TOOL => format!("{description} Host: {suffix}"),
        _ => description.to_owned(),
    });
    def.input_schema = schema.to_string();
}
