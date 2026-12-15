use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const READ_TOOL: &str = "read";
const EDIT_TOOL: &str = "edit";
const SHELL_TOOL: &str = "shell";
const EXECUTE_TOOL: &str = "execute";

fn schemas() -> ToolSchemas {
    ToolSchemas::new(
        [READ_TOOL, EDIT_TOOL, SHELL_TOOL],
        [
            (
                READ_TOOL.to_owned(),
                serde_json::json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "path": {"type": "string"},
                        "offset": {"type": "integer"},
                        "limit": {"type": "integer"}
                    },
                    "required": ["path"]
                })
                .to_string(),
            ),
            (
                EDIT_TOOL.to_owned(),
                serde_json::json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "path": {"type": "string"},
                        "old_text": {"type": "string"},
                        "new_text": {"type": "string"},
                        "replace_all": {"type": "boolean"}
                    },
                    "required": ["path", "old_text", "new_text"]
                })
                .to_string(),
            ),
            (
                SHELL_TOOL.to_owned(),
                serde_json::json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "command": {"type": "string"},
                        "workdir": {"type": "string"},
                        "timeout_ms": {"type": "integer"}
                    },
                    "required": ["command"]
                })
                .to_string(),
            ),
        ],
        [(
            EXECUTE_TOOL.to_owned(),
            serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "code": {"type": "string"},
                    "description": {"type": "string"}
                },
                "required": ["code"]
            })
            .to_string(),
        )],
    )
}

fn call(value: &serde_json::Value) -> Result<BoundedToolInput, Box<dyn std::error::Error>> {
    Ok(BoundedToolInput::new(serde_json::to_vec(value)?)?)
}

fn repair_call(
    schemas: &ToolSchemas,
    tool: &str,
    arguments: Value,
) -> TestResult<(BoundedToolInput, Option<Repair>)> {
    Ok(schemas.repair(tool, call(&arguments)?))
}

/// A model call to a served tool, screened before preparation.
fn refused(schemas: &ToolSchemas, tool: &str, input: &BoundedToolInput) -> Option<Refusal> {
    schemas.screen(tool, input, || true)
}

fn object(input: &BoundedToolInput) -> Result<Value, serde_json::Error> {
    serde_json::from_slice(input.as_bytes())
}

#[test]
fn aliases_rename_keys_and_never_touch_their_values() -> TestResult {
    let schemas = schemas();
    let anchor = "  old\r\n\tline with file_path ";
    let (repaired, change) = repair_call(
        &schemas,
        EDIT_TOOL,
        serde_json::json!({
            "file_path": "src/../lib.rs", "old_string": anchor, "new_string": "new"
        }),
    )?;
    assert_eq!(change, Some(Repair::Alias));
    assert_eq!(
        object(&repaired)?,
        serde_json::json!({"path": "src/../lib.rs", "old_text": anchor, "new_text": "new"})
    );
    // With the declared name present the alias stays and the call refuses,
    // without repeating the model's key.
    let both = call(&serde_json::json!({"path": "a", "file_path": "b"}))?;
    let (kept, change) = schemas.repair(READ_TOOL, both);
    assert_eq!(change, None);
    let refusal = refused(&schemas, READ_TOOL, &kept).ok_or("no refusal")?;
    assert_eq!(refusal.hint, Hint::UnknownParameter);
    assert!(
        refusal.detail.contains("1 unknown parameter;"),
        "{}",
        refusal.detail
    );
    assert!(!refusal.detail.contains("file_path"), "{}", refusal.detail);
    Ok(())
}

#[test]
fn only_exact_textual_scalars_become_the_declared_type() -> TestResult {
    let schemas = schemas();
    let (repaired, change) = repair_call(
        &schemas,
        READ_TOOL,
        serde_json::json!({"path": "7", "offset": "10", "limit": "5"}),
    )?;
    assert_eq!(change, Some(Repair::Coercion));
    assert_eq!(
        object(&repaired)?,
        serde_json::json!({"path": "7", "offset": 10, "limit": 5})
    );
    for kept in ["-1", "1e3", " 5", "0x5", "", "99999999999999999999"] {
        let (_, change) = repair_call(
            &schemas,
            READ_TOOL,
            serde_json::json!({"path": "a", "offset": kept}),
        )?;
        assert_eq!(change, None, "{kept:?}");
    }
    let (repaired, change) = repair_call(
        &schemas,
        EDIT_TOOL,
        serde_json::json!({"filePath": "a", "old_text": "x", "new_text": "y",
            "replace_all": "true"}),
    )?;
    assert_eq!(change, Some(Repair::AliasAndCoercion));
    assert_eq!(object(&repaired)?["replace_all"], Value::Bool(true));
    let (_, change) = repair_call(
        &schemas,
        EDIT_TOOL,
        serde_json::json!({"path": "a", "old_text": "x", "new_text": "y",
            "replace_all": "True"}),
    )?;
    assert_eq!(change, None);
    Ok(())
}

#[test]
fn shell_text_and_published_tools_are_never_rewritten() -> TestResult {
    let schemas = schemas();
    let command = r#"echo "file_path" 10 true; rm -rf "$HOME/x""#;
    let (repaired, change) = repair_call(
        &schemas,
        SHELL_TOOL,
        serde_json::json!({"command": command, "timeout_ms": "1000"}),
    )?;
    assert_eq!(change, Some(Repair::Coercion));
    assert_eq!(object(&repaired)?["command"], Value::from(command));
    let foreign = call(&serde_json::json!({"file_path": "a", "limit": "5"}))?;
    let bytes = foreign.as_bytes().to_vec();
    let (kept, change) = schemas.repair("mcp_example", foreign);
    assert_eq!((change, kept.as_bytes()), (None, bytes.as_slice()));
    assert!(refused(&schemas, "mcp_example", &kept).is_none());
    Ok(())
}

#[test]
fn hints_name_only_schema_parameters_and_close_tools() -> TestResult {
    let schemas = schemas();
    let secret = call(&serde_json::json!({"secret_token_value": "value"}))?;
    let refusal = refused(&schemas, READ_TOOL, &secret).ok_or("no refusal")?;
    assert_eq!(refusal.hint, Hint::UnknownParameter);
    assert!(refusal.detail.contains("missing required parameter `path`"));
    assert!(!refusal.detail.contains("secret") && !refusal.detail.contains("value"));
    let aliased = call(&serde_json::json!({"file_path": "a"}))?;
    let refusal = refused(&schemas, READ_TOOL, &aliased).ok_or("no refusal")?;
    assert!(
        refusal.detail.contains("(did you mean `path`?)"),
        "{}",
        refusal.detail
    );
    let empty = call(&serde_json::json!({}))?;
    assert_eq!(
        refused(&schemas, READ_TOOL, &empty).map(|r| r.hint),
        Some(Hint::MissingParameter)
    );
    assert!(refused(
        &schemas,
        READ_TOOL,
        &call(&serde_json::json!({"path": "a"}))?
    )
    .is_none());
    let unknown = schemas
        .screen("raed", &empty, || false)
        .ok_or("no refusal")?;
    assert_eq!(unknown.hint, Hint::UnknownTool);
    assert!(
        unknown.detail.ends_with("(did you mean `read`?)"),
        "{}",
        unknown.detail
    );
    // No suggestion, no early refusal: the ordinary path refuses it.
    assert!(schemas
        .screen("completely_unrelated", &empty, || false)
        .is_none());
    Ok(())
}

/// A repaired copy would keep only one of two repeated keys, so a call with
/// a repeat is neither repaired nor screened: dispatch refuses it whole.
#[test]
fn a_repeated_key_leaves_the_call_unrepaired() -> TestResult {
    let schemas = schemas();
    for raw in [
        r#"{"path":"a","path":"b","limit":"5"}"#,
        r#"{"path":"a","limit":"5","nested":{"x":1,"x":2}}"#,
    ] {
        let input = BoundedToolInput::new(raw.as_bytes().to_vec())?;
        let (kept, change) = schemas.repair(READ_TOOL, input);
        assert_eq!((change, kept.as_bytes()), (None, raw.as_bytes()));
        assert!(refused(&schemas, READ_TOOL, &kept).is_none());
    }
    // `execute` is published beside the catalog; a repeat there is refused too.
    let code = BoundedToolInput::new(br#"{"code":"a","code":"b"}"#.to_vec())?;
    let refusal = schemas
        .repeated(EXECUTE_TOOL, &code)
        .ok_or("a repeat on execute was not refused")?;
    assert!(
        refusal.detail.ends_with("execute takes: code, description"),
        "{}",
        refusal.detail
    );
    Ok(())
}
