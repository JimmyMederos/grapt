//! Wire vocabulary shared by the compiler and read-only views of recorded calls.
//! Historical decoding never changes the stored bytes or authorizes an effect.

use super::{LensId, LensPin, LensVersion};
use std::collections::BTreeMap;

pub const READ_PAGE_LINES: u64 = 2_000;

/// EndLine is an inclusive coordinate, whereas limit counts lines.
pub fn inclusive_limit(start: u64, end: u64) -> Option<u64> {
    let count = end.checked_sub(start)?.checked_add(1)?;
    (start > 0 && count <= READ_PAGE_LINES).then_some(count)
}

pub type Parameters = &'static [(&'static str, &'static str)];

/// Canonical -> wire. EndLine needs the range codec in addition to the rename.
pub fn google_v2_spec(tool: &str, posix: bool, background: bool) -> (&str, Parameters) {
    match tool {
        "read" => (
            "read_file",
            &[
                ("path", "Path"),
                ("offset", "StartLine"),
                ("limit", "EndLine"),
            ],
        ),
        "edit" => (
            "edit_file",
            &[
                ("path", "Path"),
                ("old_text", "Target"),
                ("new_text", "Replacement"),
                ("replace_all", "ReplaceAll"),
            ],
        ),
        "write" => ("write_file", &[("path", "Path"), ("content", "Content")]),
        "shell" if posix && background => (
            "run_command",
            &[
                ("command", "CommandLine"),
                ("description", "toolSummary"),
                ("timeout_ms", "WaitMsBeforeAsync"),
            ],
        ),
        "shell" if posix => (
            "run_command",
            &[("command", "CommandLine"), ("description", "toolSummary")],
        ),
        "send_message" => (
            "send_message",
            &[("target", "Recipient"), ("message", "Message")],
        ),
        other => (other, &[]),
    }
}

/// Only these additional spellings recover on the Antigravity surface.
pub fn google_v2_aliases(tool: &str) -> Parameters {
    match tool {
        "read" => &[
            ("offset", "startLine"),
            ("offset", "start_line"),
            ("limit", "endLine"),
            ("limit", "end_line"),
        ],
        "edit" => &[
            ("old_text", "target"),
            ("new_text", "replacement"),
            ("replace_all", "replaceAll"),
        ],
        "shell" => &[("command", "commandLine"), ("description", "ToolSummary")],
        "send_message" => &[("target", "recipient")],
        "list" => &[("path", "Path"), ("limit", "Limit")],
        "glob" | "grep" => &[("path", "Path"), ("pattern", "Pattern"), ("limit", "Limit")],
        _ => &[],
    }
}

/// Some history surfaces carry only canonical tool names plus original argument
/// keys. Others carry the wire name. Never infer a dialect from a value.
pub fn recorded_tool(tool: &str) -> &str {
    match tool {
        "read_file" | "Read" => "read",
        "edit_file" | "replace" | "Edit" => "edit",
        "write_file" | "Write" => "write",
        "run_command" | "run_shell_command" | "Bash" => "shell",
        other => other,
    }
}

/// Decode a parsed object for display or evidence only. A recorded pin takes
/// precedence. Without one, recognize only the vocabulary of this tool. The
/// generic map keeps JSON dependencies out of the foundation crate.
pub fn recorded_arguments<M, V>(
    pin: Option<LensPin>,
    tool: &str,
    fields: M,
    number: fn(&V) -> Option<u64>,
) -> Option<M>
where
    M: IntoIterator<Item = (String, V)> + FromIterator<(String, V)>,
    V: From<u64>,
{
    let canonical = recorded_tool(tool);
    let google = pin.is_none_or(|p| p.id == LensId::Google && p.version == LensVersion::V2);
    let (_, params) = google_v2_spec(canonical, true, true);
    let mut decoded = BTreeMap::new();
    let mut inclusive = false;
    for (key, value) in fields {
        let mapped = google
            .then(|| {
                params
                    .iter()
                    .chain(google_v2_aliases(canonical))
                    .find_map(|&(name, wire)| (wire == key).then_some(name))
            })
            .flatten();
        let legacy = match (canonical, key.as_str()) {
            ("edit", "old_string" | "oldText") => Some("old_text"),
            ("edit", "new_string" | "newText") => Some("new_text"),
            (
                "read" | "read_lines" | "edit" | "write" | "edit_notebook" | "read_notebook"
                | "view_image",
                "file_path" | "filePath" | "filepath" | "file",
            ) => Some("path"),
            ("write", "text") => Some("content"),
            _ => None,
        };
        if canonical == "read" && mapped == Some("offset") && !matches!(number(&value), Some(1..)) {
            return None;
        }
        inclusive |= canonical == "read" && mapped == Some("limit");
        let name = mapped.or(legacy).map_or(key, str::to_owned);
        if decoded.insert(name, value).is_some() {
            return None;
        }
    }
    if inclusive {
        let start = match decoded.get("offset") {
            Some(value) => number(value)?,
            None => 1,
        };
        let count = inclusive_limit(start, number(decoded.get("limit")?)?)?;
        decoded.insert("limit".into(), V::from(count));
    }
    Some(decoded.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Map, Value};

    #[test]
    fn recorded_pin_controls_pascal_case_and_never_maps_target_to_path(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let decode = |spelling: &str| -> Result<_, Box<dyn std::error::Error>> {
            let fields: Map<String, Value> =
                serde_json::from_str(r#"{"Path":"p","Target":"other.rs"}"#)?;
            Ok(
                recorded_arguments(Some(spelling.parse()?), "edit", fields, Value::as_u64)
                    .ok_or("arguments")?,
            )
        };
        let edit = decode("google@2+sh")?;
        assert_eq!(edit["path"], "p");
        assert_eq!(edit["old_text"], "other.rs");
        assert!(!edit.contains_key("target"));
        for other in ["google@1+sh", "canonical@2+sh", "google@3+sh"] {
            assert!(!decode(other)?.contains_key("path"));
        }
        Ok(())
    }
}
