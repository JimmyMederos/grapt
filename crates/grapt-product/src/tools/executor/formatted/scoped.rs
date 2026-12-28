//! Scoped guidance belongs to the completed tool result, never to the
//! checkpoint receipt or the session-wide instruction journal.
use grapt_extensions::instructions::{scoped_for_read, MAX_SCOPED_BYTES, SCOPED_EDIT_PRECEDENCE};
use grapt_tools::local::search::OUTPUT_BYTES;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const INCOMPLETE: &str =
    "Scoped instructions exceed the output bound. Check instruction files and rules for the edited paths directly.";

/// Planned paths are sorted and unique, including both sides of a move.
/// Match rules for each file independently, then charge each source once.
/// Record applicability because a rule's glob may match only some siblings.
pub(super) fn annotate(root: &Path, paths: &[PathBuf], output: Vec<u8>) -> Vec<u8> {
    let output = bound_base(output);
    let mut rows = Vec::<Value>::new();
    let mut seen = BTreeMap::<String, usize>::new();
    let mut remaining = MAX_SCOPED_BYTES;
    let mut metadata = MAX_SCOPED_BYTES;
    let mut incomplete = None;
    'files: for path in paths {
        let read = scoped_for_read(root, &root.join(path));
        if let Some(detail) = read.incomplete() {
            incomplete.get_or_insert(detail);
        }
        let target = path
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");
        for instruction in read.instructions {
            let cost = target.len() + instruction.path.len();
            let Some(left) = metadata.checked_sub(cost) else {
                incomplete = Some(INCOMPLETE.into());
                break 'files;
            };
            metadata = left;
            if let Some(&index) = seen.get(&instruction.path) {
                if let Some(targets) = rows[index]["appliesTo"].as_array_mut() {
                    targets.push(target.clone().into());
                }
                continue;
            }
            seen.insert(instruction.path.clone(), rows.len());
            let bytes = instruction.content.as_ref().map_or(0, String::len);
            let mut row = if let Some(left) = remaining.checked_sub(bytes) {
                remaining = left;
                instruction.into_json()
            } else {
                json!({"path": instruction.path, "unavailable": "scoped instructions exceed 64 KiB"})
            };
            row["appliesTo"] = json!([target]);
            rows.push(row);
        }
    }
    if rows.is_empty() && incomplete.is_none() {
        return output;
    }
    let Ok(Value::Object(mut receipt)) = serde_json::from_slice(&output) else {
        // Preserve an already degraded diagnostic receipt.
        grapt_extensions::server_log::warn("Scoped instructions unavailable: invalid file receipt");
        return output;
    };
    receipt.insert("scopedPrecedence".into(), SCOPED_EDIT_PRECEDENCE.into());
    receipt.insert("scopedInstructions".into(), rows.into());
    if let Some(reason) = incomplete {
        receipt.insert("scopedIncomplete".into(), reason.into());
    }
    // Escaping alone can put a valid 64 KiB source over the encoded limit.
    let encode = |value: &serde_json::Map<String, Value>| {
        serde_json::to_vec(value)
            .ok()
            .filter(|bytes| bytes.len() <= OUTPUT_BYTES)
    };
    if let Some(bytes) = encode(&receipt) {
        return bytes;
    }
    receipt.remove("scopedPrecedence");
    receipt.remove("scopedInstructions");
    receipt.insert("scopedIncomplete".into(), INCOMPLETE.into());
    encode(&receipt).unwrap_or_else(|| {
        grapt_extensions::server_log::warn(INCOMPLETE);
        output
    })
}

/// Even without guidance, an annotated receipt can exhaust the wire budget.
/// Preserve the completion and user-facing notices before optional detail.
fn bound_base(output: Vec<u8>) -> Vec<u8> {
    if output.len() <= OUTPUT_BYTES {
        return output;
    }
    if let Ok(Value::Object(mut receipt)) = serde_json::from_slice(&output) {
        receipt.retain(|key, _| {
            matches!(
                key.as_str(),
                "complete" | "undoUnavailable" | "staleNotice" | "path" | "sha256"
            )
        });
        receipt.insert(
            "receiptIncomplete".into(),
            "File mutation completed. Receipt details exceeded the output bound.".into(),
        );
        if let Ok(bytes) = serde_json::to_vec(&receipt) {
            if bytes.len() <= OUTPUT_BYTES {
                return bytes;
            }
        }
    }
    br#"{"receiptIncomplete":"File mutation completed. Receipt exceeded the output bound."}"#
        .to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(unix)]
    #[test]
    fn patch_keeps_literal_backslashes_distinct_from_separators(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::tools::{
            coding::{patch, CodingTarget},
            EffectTarget,
        };
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        for name in ["a/b", r"a\b"] {
            fs::create_dir_all(root.join(name))?;
            fs::write(root.join(name).join("AGENTS.md"), name)?;
        }
        let patch = "*** Begin Patch\n*** Add File: a/b/file\n+one\n*** Add File: a\\b/file\n+two\n*** End Patch";
        let input =
            grapt_runtime::BoundedToolInput::new(serde_json::to_vec(&json!({"input": patch}))?)?;
        let prepared = patch::apply_patch::prepare(&root, &input)?;
        let EffectTarget::Coding(CodingTarget::Patch(plan)) = prepared.target else {
            return Err("expected patch".into());
        };
        let paths = patch::planned_files(&root, &plan, &input)?.paths();
        let output = patch::run_observed(&root, &plan, &input, None)?.output?;
        let result: Value = serde_json::from_slice(&annotate(&root, &paths, output))?;
        let rows = result["scopedInstructions"]
            .as_array()
            .ok_or("instructions")?;
        assert_eq!(rows.len(), 2);
        for (row, name) in rows.iter().zip(["a/b", r"a\b"]) {
            assert_eq!(row["path"], format!("{name}/AGENTS.md"));
            assert_eq!(row["content"], name);
            assert_eq!(row["appliesTo"], json!([format!("{name}/file")]));
        }
        Ok(())
    }

    #[test]
    fn final_budget_counts_undo_and_stale_notices_before_escaped_guidance(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::tools::executor::formatted::Published;
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::create_dir(root.join("sub"))?;
        fs::write(root.join("sub/AGENTS.md"), "\x01".repeat(40_000))?;
        let paths = vec![PathBuf::from("sub/file")];
        let receipt = |len| serde_json::to_vec(&json!({"complete":true, "diff":"x".repeat(len)}));
        let size = annotate(root, &paths, receipt(0)?).len();
        assert!(size > 240_000);
        let output = receipt(OUTPUT_BYTES - size)?;
        assert_eq!(annotate(root, &paths, output.clone()).len(), OUTPUT_BYTES);
        let published = Published {
            output,
            workspace_paths: Some(paths),
        };
        let bytes = published.finish(root, true, Some("stale".into()))?;
        assert!(bytes.len() <= OUTPUT_BYTES);
        let result: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(result["complete"], true);
        assert!(result["undoUnavailable"].is_string());
        assert_eq!(result["staleNotice"], "stale");
        assert_eq!(result["scopedIncomplete"], INCOMPLETE);
        Ok(())
    }

    #[test]
    fn one_budget_covers_distinct_scopes_and_never_loses_the_edit_receipt(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let receipt = br#"{"complete":true}"#;
        let paths = ["a/file", "b/file", "c/file"].map(PathBuf::from);
        for name in ["a", "b", "c"] {
            fs::create_dir(root.join(name))?;
        }
        fs::write(root.join("a/AGENTS.md"), "a".repeat(MAX_SCOPED_BYTES))?;
        fs::write(root.join("b/AGENTS.md"), "over budget")?;
        fs::write(root.join("c/AGENTS.md"), [0xff])?;
        let result: Value = serde_json::from_slice(&annotate(root, &paths, receipt.to_vec()))?;
        let rows = &result["scopedInstructions"];
        assert_eq!(result["complete"], true);
        assert_eq!(
            rows[0]["content"].as_str().map(str::len),
            Some(MAX_SCOPED_BYTES)
        );
        assert!(rows[1]["unavailable"]
            .as_str()
            .is_some_and(|s| s.contains("64 KiB")));
        assert!(rows[2]["unavailable"]
            .as_str()
            .is_some_and(|s| s.contains("UTF-8")));
        let large = json!({"complete":true,"diff":"x".repeat(OUTPUT_BYTES - 512)});
        let bytes = annotate(root, &paths, serde_json::to_vec(&large)?);
        assert!(bytes.len() <= OUTPUT_BYTES);
        let mut result: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(
            result
                .as_object_mut()
                .ok_or("receipt")?
                .remove("scopedIncomplete"),
            Some(INCOMPLETE.into())
        );
        assert_eq!(result, large);
        Ok(())
    }
}
