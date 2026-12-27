use super::*;
use crate::tools::tests::Scratch;

const PDF: &[u8] = include_bytes!("../../../../grapt-tools/tests/fixtures/pdf/pages.pdf");
const NOTEBOOK: &[u8] =
    include_bytes!("../../../../grapt-tools/tests/fixtures/notebook/cells.ipynb");

fn input(raw: &str) -> Result<BoundedToolInput, String> {
    BoundedToolInput::new(raw.as_bytes().to_vec()).map_err(|error| error.to_string())
}

fn prepared(
    root: &Path,
    tool: &str,
    raw: &str,
) -> Result<(PreparedEffect, BoundedToolInput), String> {
    let input = input(raw)?;
    let prepared = crate::tools::prepare_effect(root, tool, &input, &Default::default())?;
    Ok((prepared, input))
}

#[test]
fn documents_are_first_class_tools_under_ordinary_file_authority() -> Result<(), String> {
    let names: Vec<_> = catalog::definitions()
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    for tool in [READ_PDF_TOOL, READ_NOTEBOOK_TOOL, EDIT_NOTEBOOK_TOOL] {
        assert!(
            names.iter().any(|name| name == tool),
            "{tool} is not offered"
        );
        assert!(catalog::BUILTIN_TOOL_NAMES.contains(&tool));
    }
    assert!(plan_mode::allows_tool(READ_PDF_TOOL) && plan_mode::allows_tool(READ_NOTEBOOK_TOOL));
    assert!(!plan_mode::allows_tool(EDIT_NOTEBOOK_TOOL));
    let scratch = Scratch::new()?;
    std::fs::write(scratch.0.join("paper.pdf"), PDF).map_err(|error| error.to_string())?;
    std::fs::write(scratch.0.join("cells.ipynb"), NOTEBOOK).map_err(|error| error.to_string())?;
    for (tool, raw, action, class, write) in [
        (
            READ_PDF_TOOL,
            r#"{"path":"paper.pdf","pages":"1"}"#,
            "read",
            EffectClass::FilesystemRead,
            false,
        ),
        (
            READ_NOTEBOOK_TOOL,
            r#"{"path":"cells.ipynb"}"#,
            "read",
            EffectClass::FilesystemRead,
            false,
        ),
        (
            EDIT_NOTEBOOK_TOOL,
            r#"{"path":"cells.ipynb","operation":"delete","cell_index":0}"#,
            "fs.modify",
            EffectClass::FilesystemWrite,
            true,
        ),
    ] {
        let effect = prepared(&scratch.0, tool, raw)?.0;
        assert_eq!(effect.action, action, "{tool}");
        // A notebook edit grants the path for writing, the same authority `edit` derives.
        let expected = filesystem_capability(class, &effect.resource, write);
        assert_eq!(effect.capability, expected, "{tool}");
    }
    // A malformed request refuses before anyone is asked to approve it.
    assert!(prepared(
        &scratch.0,
        READ_PDF_TOOL,
        r#"{"path":"paper.pdf","pages":"0"}"#
    )
    .is_err());
    let ambiguous =
        r#"{"path":"cells.ipynb","operation":"delete","cell_index":0,"cell_id":"intro"}"#;
    assert!(prepared(&scratch.0, EDIT_NOTEBOOK_TOOL, ambiguous).is_err());
    Ok(())
}

#[test]
fn pdf_and_notebook_reads_return_their_text() -> Result<(), String> {
    let scratch = Scratch::new()?;
    std::fs::write(scratch.0.join("paper.pdf"), PDF).map_err(|error| error.to_string())?;
    std::fs::write(scratch.0.join("cells.ipynb"), NOTEBOOK).map_err(|error| error.to_string())?;
    let read = |tool, raw| -> Result<String, String> {
        let (prepared, input) = prepared(&scratch.0, tool, raw)?;
        let EffectTarget::Document(expected) = prepared.target else {
            return Err(format!("{tool} prepared another effect"));
        };
        let bytes =
            run_document(&scratch.0, &expected, &input).map_err(|error| error.to_string())?;
        String::from_utf8(bytes).map_err(|error| error.to_string())
    };
    let pages = read(READ_PDF_TOOL, r#"{"path":"paper.pdf","pages":"1-2"}"#)?;
    assert_eq!(
        pages,
        "--- page 1 ---\nFirst (literal) endstream\ncafé\n--- page 2 ---\nSecond page\n"
    );
    // Replace one stream's filter without moving any cross-reference offsets.
    let mut partial = PDF.to_vec();
    let start = partial
        .windows(11)
        .position(|w| w == b"FlateDecode")
        .ok_or("filter")?;
    partial[start..start + 11].copy_from_slice(b"JBIG2Decode");
    std::fs::write(scratch.0.join("partial.pdf"), partial).map_err(|error| error.to_string())?;
    let partial = read(READ_PDF_TOOL, r#"{"path":"partial.pdf","pages":"1-2"}"#)?;
    assert!(partial.contains("page 2 unreadable (unsupported PDF feature: stream filter)"));
    assert!(partial.contains("--- page 1 ---\nFirst (literal)"));
    assert!(read(READ_PDF_TOOL, r#"{"path":"partial.pdf","pages":"2"}"#).is_err());
    let cells: serde_json::Value = serde_json::from_str(&read(
        READ_NOTEBOOK_TOOL,
        r#"{"path":"cells.ipynb","start":1}"#,
    )?)
    .map_err(|error| error.to_string())?;
    assert_eq!(cells["total_cells"], 3);
    assert_eq!(cells["cells"][0]["source"], "print('sample')");
    assert_eq!(cells["cells"][0]["cell_type"], "code");
    assert!(cells["next_start"].is_null() && cells["cells"][0].get("outputs").is_none());
    Ok(())
}

#[test]
fn notebook_edits_publish_one_cell_change_and_refuse_a_changed_file() -> Result<(), String> {
    let scratch = Scratch::new()?;
    let path = scratch.0.join("cells.ipynb");
    std::fs::write(&path, NOTEBOOK).map_err(|error| error.to_string())?;
    let raw = r#"{"path":"cells.ipynb","operation":"replace","cell_id":"cell-0","source":"print('edited')"}"#;
    let (prepared, edit) = prepared(&scratch.0, EDIT_NOTEBOOK_TOOL, raw)?;
    let EffectTarget::NotebookEdit(expected) = prepared.target else {
        return Err("edit_notebook prepared another effect".to_owned());
    };
    let file = prepare_edit(&scratch.0, &expected, &edit).map_err(|error| error.to_string())?;
    file.run_bytes(&scratch.0)
        .map_err(|error| error.to_string())?;
    let after = Notebook::from_bytes(&std::fs::read(&path).map_err(|error| error.to_string())?)
        .map_err(|error| error.to_string())?;
    let cells: Vec<_> = after.read_cells().map(|cell| cell.source).collect();
    assert_eq!(cells, ["# Report\r\nA notebook.", "print('edited')", ""]);
    // The bytes a change was computed from must still be the file's bytes.
    let file = prepare_edit(&scratch.0, &expected, &edit).map_err(|error| error.to_string())?;
    std::fs::write(&path, NOTEBOOK).map_err(|error| error.to_string())?;
    assert!(
        file.run_bytes(&scratch.0).is_err(),
        "a concurrent change was overwritten"
    );
    assert_eq!(
        std::fs::read(&path).map_err(|error| error.to_string())?,
        NOTEBOOK
    );
    Ok(())
}

#[test]
fn read_defaults_to_400_lines_and_explicit_limit_returns_all() -> Result<(), String> {
    let scratch = Scratch::new()?;
    let text: String = (1..=450).map(|number| format!("line {number}\n")).collect();
    std::fs::write(scratch.0.join("many.txt"), text).map_err(|error| error.to_string())?;
    let read = |raw: &str| -> Result<String, String> {
        let (prepared_effect, input) = prepared(&scratch.0, READ_TOOL, raw)?;
        let EffectTarget::Read(expected) = prepared_effect.target else {
            return Err("read prepared another effect".to_owned());
        };
        String::from_utf8(
            run_read(&scratch.0, &expected, &input).map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())
    };
    let default = read(r#"{"path":"many.txt"}"#)?;
    assert!(default.starts_with("1: line 1\n"), "{default}");
    assert_eq!(
        default
            .lines()
            .filter(|line| line.contains(": line "))
            .count(),
        400,
        "{default}"
    );
    assert!(default.contains("400: line 400\n"), "{default}");
    assert!(!default.contains("401: line 401"), "{default}");
    assert!(
        default.contains("[Output truncated. Continue reading with offset: 401]"),
        "{default}"
    );
    assert!(default.contains("[sha256 for patch: "), "{default}");
    let rest = read(r#"{"path":"many.txt","offset":401}"#)?;
    assert!(rest.starts_with("401: line 401\n"), "{rest}");
    assert!(rest.contains("450: line 450\n"), "{rest}");
    assert!(!rest.contains("400: line 400"), "{rest}");
    assert!(!rest.contains("[Output truncated."), "{rest}");
    let explicit = read(r#"{"path":"many.txt","limit":500}"#)?;
    assert_eq!(
        explicit
            .lines()
            .filter(|line| line.contains(": line "))
            .count(),
        450,
        "{explicit}"
    );
    assert!(explicit.contains("450: line 450\n"), "{explicit}");
    assert!(!explicit.contains("[Output truncated."), "{explicit}");
    // Only a read that chose its lines is told which it got.
    assert!(!default.contains("[Lines "), "{default}");
    assert!(rest.contains("\n[Lines 401-450 of 450]\n"), "{rest}");
    assert!(explicit.contains("\n[Lines 1-450 of 450]\n"), "{explicit}");
    Ok(())
}
