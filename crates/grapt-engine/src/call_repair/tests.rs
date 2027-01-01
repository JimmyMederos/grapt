use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const READ_TOOL: &str = "read";
const EDIT_TOOL: &str = "edit";
const SHELL_TOOL: &str = "shell";
const EXECUTE_TOOL: &str = "execute";
const GREP_TOOL: &str = "grep";
const GLOB_TOOL: &str = "glob";
const LIST_TOOL: &str = "list";
const WRITE_TOOL: &str = "write";
const READ_HISTORY_TOOL: &str = "read_history";
const UPDATE_PLAN_TOOL: &str = "update_plan";
const EXEC_COMMAND_TOOL: &str = "exec_command";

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

fn closed_schema(props: Value, required: &[&str]) -> String {
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "properties": props,
        "required": required,
    })
    .to_string()
}

fn agent_message_defs() -> [(String, String); 3] {
    use serde_json::json;
    [
        (
            "send_message".into(),
            closed_schema(
                json!({"agent_id":{"type":"string"},"message":{"type":"string"}}),
                &["agent_id", "message"],
            ),
        ),
        (
            "spawn_agent".into(),
            closed_schema(
                json!({"task_name":{"type":"string"},"message":{"type":"string"}}),
                &["task_name", "message"],
            ),
        ),
        (
            "followup_task".into(),
            closed_schema(
                json!({"task_name":{"type":"string"},"message":{"type":"string"}}),
                &["task_name", "message"],
            ),
        ),
    ]
}

fn extended_schemas() -> ToolSchemas {
    use serde_json::json;
    let mut defs = vec![
        (
            READ_TOOL.into(),
            closed_schema(
                json!({"path":{"type":"string"},"offset":{"type":"integer"},"limit":{"type":"integer"}}),
                &["path"],
            ),
        ),
        (
            SHELL_TOOL.into(),
            closed_schema(
                json!({"command":{"type":"string"},"timeout_ms":{"type":"integer"}}),
                &["command"],
            ),
        ),
        (
            GREP_TOOL.into(),
            closed_schema(
                json!({"pattern":{"type":"string"},"case_sensitive":{"type":"boolean"},"include_ignored":{"type":"boolean"},"path":{"type":"string"},"limit":{"type":"integer"}}),
                &["pattern"],
            ),
        ),
        (
            GLOB_TOOL.into(),
            closed_schema(
                json!({"pattern":{"type":"string"},"path":{"type":"string"},"limit":{"type":"integer"},"include_ignored":{"type":"boolean"}}),
                &["pattern"],
            ),
        ),
        (
            LIST_TOOL.into(),
            closed_schema(
                json!({"path":{"type":["string","null"]},"limit":{"type":"integer"},"include_ignored":{"type":"boolean"}}),
                &[],
            ),
        ),
        (
            READ_HISTORY_TOOL.into(),
            closed_schema(
                json!({"message":{"type":["string","null"]},"cursor":{"type":["string","null"]},"offset":{"type":["integer","null"]}}),
                &[],
            ),
        ),
        (
            UPDATE_PLAN_TOOL.into(),
            closed_schema(
                json!({"explanation":{"type":"string"},"plan":{"type":"array"}}),
                &["plan"],
            ),
        ),
        (
            WRITE_TOOL.into(),
            closed_schema(
                json!({"path":{"type":"string"},"content":{"type":"string"}}),
                &["path", "content"],
            ),
        ),
        (
            EXEC_COMMAND_TOOL.into(),
            closed_schema(
                json!({"cmd":{"type":"string"},"yield_time_ms":{"type":"integer"},"timeout_ms":{"type":"integer"},"max_output_tokens":{"type":"integer"}}),
                &["cmd"],
            ),
        ),
    ];
    defs.extend(agent_message_defs());
    ToolSchemas::new(
        [
            READ_TOOL,
            SHELL_TOOL,
            GREP_TOOL,
            GLOB_TOOL,
            LIST_TOOL,
            READ_HISTORY_TOOL,
            UPDATE_PLAN_TOOL,
            WRITE_TOOL,
            EXEC_COMMAND_TOOL,
            "send_message",
            "spawn_agent",
            "followup_task",
        ],
        defs,
        std::iter::empty::<(String, String)>(),
    )
}

#[test]
fn public_decode_refusals_are_exact_and_tool_scoped() {
    use crate::tool_lens::refusal;
    let schemas = extended_schemas();
    for (tool, cause) in [
        ("write", refusal::OVERWRITE),
        ("write", refusal::WRITE_OBJECT),
        ("read", refusal::START_LINE),
        ("read", refusal::END_LINE),
        ("shell", refusal::WAIT),
        ("read", refusal::ENCODING),
    ] {
        assert!(schemas.is_public_refusal(tool, cause));
        assert!(!schemas.is_public_refusal(tool, &format!("{cause} extra")));
    }
    assert!(!schemas.is_public_refusal("read", refusal::WAIT));
}

/// Names only: `close_tools` hints read `builtin_names`, so no definitions
/// are needed to exercise them.
fn hint_schemas() -> ToolSchemas {
    ToolSchemas::new(
        [
            "read",
            "edit",
            "write",
            "glob",
            "grep",
            "list",
            "patch",
            "apply_patch",
            "shell",
            "exec_command",
            "web_fetch",
            "read_notebook",
            "edit_notebook",
            "spawn_agent",
            "update_plan",
        ],
        std::iter::empty::<(String, String)>(),
        std::iter::empty::<(String, String)>(),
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

#[test]
fn ambiguous_competing_aliases_leave_the_call_unchanged() -> TestResult {
    let schemas = schemas();
    for arguments in [
        serde_json::json!({"file_path": "a.rs", "filePath": "b.rs"}),
        serde_json::json!({"file_path": "a", "filepath": "b", "file": "c"}),
        serde_json::json!({"path": "a", "file_path": "b", "filePath": "c"}),
    ] {
        let input = call(&arguments)?;
        let bytes = input.as_bytes().to_vec();
        let (kept, change) = schemas.repair(READ_TOOL, input);
        assert_eq!(change, None);
        assert_eq!(kept.as_bytes(), bytes.as_slice());
        let refusal =
            refused(&schemas, READ_TOOL, &kept).ok_or("an ambiguous call was not refused")?;
        assert_eq!(refusal.hint, Hint::UnknownParameter);
    }
    // A single competing alias still renames.
    let (repaired, change) =
        repair_call(&schemas, READ_TOOL, serde_json::json!({"filePath": "a.rs"}))?;
    assert_eq!(change, Some(Repair::Alias));
    assert_eq!(object(&repaired)?, serde_json::json!({"path": "a.rs"}));
    // Mixed call: competing path aliases alongside coercible offset and
    // another alias must leave the entire input untouched (zero mutation).
    let mixed = call(&serde_json::json!({
        "file_path": "a.rs",
        "filePath": "b.rs",
        "offset": "3",
        "num_lines": 5
    }))?;
    let (repaired, change) = extended_schemas().repair(READ_TOOL, mixed.clone());
    assert_eq!(change, None);
    assert_eq!(repaired.as_bytes(), mixed.as_bytes());
    Ok(())
}

#[test]
fn new_aliases_rename_only_where_the_schema_declares_the_target() -> TestResult {
    use serde_json::json;
    let schemas = extended_schemas();
    let plan = json!([{"step": "one", "status": "pending"}]);
    for (tool, input, want_change, want_obj) in [
        (
            READ_TOOL,
            json!({"file":"a.rs","start_line":2,"num_lines":10}),
            Some(Repair::Alias),
            json!({"path":"a.rs","offset":2,"limit":10}),
        ),
        (
            READ_TOOL,
            json!({"file":"a.rs","startLine":3,"line_count":7}),
            Some(Repair::Alias),
            json!({"path":"a.rs","offset":3,"limit":7}),
        ),
        (
            LIST_TOOL,
            json!({"directory":"src","includeIgnored":true}),
            Some(Repair::Alias),
            json!({"path":"src","include_ignored":true}),
        ),
        (
            GREP_TOOL,
            json!({"query":"needle","dir":"src","caseSensitive":true}),
            Some(Repair::Alias),
            json!({"pattern":"needle","path":"src","case_sensitive":true}),
        ),
        (
            GREP_TOOL,
            json!({"search":"needle"}),
            Some(Repair::Alias),
            json!({"pattern":"needle"}),
        ),
        (
            SHELL_TOOL,
            json!({"command":"ls","timeoutMs":"6000"}),
            Some(Repair::AliasAndCoercion),
            json!({"command":"ls","timeout_ms":6000}),
        ),
        (
            READ_HISTORY_TOOL,
            json!({"messageId":"msg-1","offset":"128"}),
            Some(Repair::AliasAndCoercion),
            json!({"message":"msg-1","offset":128}),
        ),
        (
            READ_HISTORY_TOOL,
            json!({"message_id":"msg-2"}),
            Some(Repair::Alias),
            json!({"message":"msg-2"}),
        ),
        (
            UPDATE_PLAN_TOOL,
            json!({"steps": plan}),
            Some(Repair::Alias),
            json!({"plan": plan}),
        ),
        (
            UPDATE_PLAN_TOOL,
            json!({"todos": plan}),
            Some(Repair::Alias),
            json!({"plan": plan}),
        ),
        (
            WRITE_TOOL,
            json!({"path":"a","text":"hello"}),
            Some(Repair::Alias),
            json!({"path":"a","content":"hello"}),
        ),
        (
            EXEC_COMMAND_TOOL,
            json!({"cmd":"ls","yieldTimeMs":1000,"maxOutputTokens":100}),
            Some(Repair::Alias),
            json!({"cmd":"ls","yield_time_ms":1000,"max_output_tokens":100}),
        ),
    ] {
        let (repaired, change) = repair_call(&schemas, tool, input)?;
        assert_eq!(change, want_change, "{tool}");
        assert_eq!(object(&repaired)?, want_obj, "{tool}");
    }
    Ok(())
}

#[test]
fn scoped_aliases_never_cross_tool_semantics() -> TestResult {
    use serde_json::json;
    let schemas = extended_schemas();
    for (tool, input) in [
        (READ_TOOL, json!({"text":"hello"})),
        (READ_TOOL, json!({"directory":"src"})),
        (SHELL_TOOL, json!({"command":"ls","timeout":30})),
        (READ_HISTORY_TOOL, json!({"start_line":2})),
        (GLOB_TOOL, json!({"pattern":"*.rs","num_lines":5})),
        (LIST_TOOL, json!({"line_count":5})),
        (
            "send_message",
            json!({"agent_id":"a1","message_id":"msg-1"}),
        ),
        ("spawn_agent", json!({"task_name":"t1","messageId":"msg-1"})),
        (
            "followup_task",
            json!({"task_name":"t1","message_id":"msg-1"}),
        ),
    ] {
        let (repaired, change) = repair_call(&schemas, tool, input.clone())?;
        assert_eq!(change, None, "{tool}");
        assert_eq!(object(&repaired)?, input, "{tool}");
    }
    Ok(())
}

#[test]
fn nullable_union_schemas_coerce_only_single_non_null_types() -> TestResult {
    let schemas = ToolSchemas::new(
        ["nullable"],
        [(
            "nullable".to_owned(),
            serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "count": {"type": ["integer", "null"]},
                    "flag": {"type": ["null", "boolean"]},
                    "plain": {"type": ["null", "integer"]},
                    "mixed": {"type": ["integer", "string"]},
                    "either": {"type": ["boolean", "null", "integer"]},
                    "label": {"type": ["string", "null"]}
                },
                "required": []
            })
            .to_string(),
        )],
        std::iter::empty::<(String, String)>(),
    );
    let (repaired, change) = repair_call(
        &schemas,
        "nullable",
        serde_json::json!({
            "count": "42", "flag": "true", "plain": "7",
            "mixed": "3", "either": "true", "label": "x"
        }),
    )?;
    assert_eq!(change, Some(Repair::Coercion));
    assert_eq!(
        object(&repaired)?,
        serde_json::json!({
            "count": 42, "flag": true, "plain": 7,
            "mixed": "3", "either": "true", "label": "x"
        })
    );
    Ok(())
}

#[test]
fn cross_harness_unknown_tool_hints_only_name_present_builtins() -> TestResult {
    let schemas = hint_schemas();
    assert_eq!(schemas.close_tools("Bash"), ["exec_command", "shell"]);
    assert_eq!(
        schemas.close_tools("run_shell_command"),
        ["exec_command", "shell"]
    );
    assert_eq!(
        schemas.close_tools("run_command"),
        ["exec_command", "shell"]
    );
    assert_eq!(schemas.close_tools("update_steps"), ["update_plan"]);
    assert_eq!(schemas.close_tools("invoke_subagent"), ["spawn_agent"]);
    assert_eq!(schemas.close_tools("TodoWrite"), ["update_plan"]);
    assert_eq!(schemas.close_tools("LS"), ["list"]);
    assert_eq!(schemas.close_tools("NotebookEdit"), ["edit_notebook"]);
    assert_eq!(schemas.close_tools("notebookread"), ["read_notebook"]);
    assert_eq!(schemas.close_tools("MultiEdit"), ["apply_patch", "patch"]);
    // `patch` is also within edit distance 2 of `fetch`, so it joins the hint.
    assert_eq!(schemas.close_tools("Fetch"), ["web_fetch", "patch"]);
    assert_eq!(schemas.close_tools("Agent"), ["spawn_agent"]);
    assert_eq!(schemas.close_tools("cat"), ["read"]);
    assert_eq!(schemas.close_tools("ripgrep"), ["grep"]);
    assert_eq!(schemas.close_tools("find_by_name"), ["glob"]);
    let empty = call(&serde_json::json!({}))?;
    let refusal = schemas
        .screen("Bash", &empty, || false)
        .ok_or("no hint for Bash")?;
    assert_eq!(refusal.hint, Hint::UnknownTool);
    assert!(
        refusal.detail.contains("`exec_command`") && refusal.detail.contains("`shell`"),
        "{}",
        refusal.detail
    );
    // Aliases name only tools actually present: with no shell-like tool,
    // there is no hint and the ordinary path refuses the call.
    let sparse = ToolSchemas::new(
        [READ_TOOL, EDIT_TOOL],
        std::iter::empty::<(String, String)>(),
        std::iter::empty::<(String, String)>(),
    );
    assert!(sparse.close_tools("Bash").is_empty());
    assert!(sparse.close_tools("TodoWrite").is_empty());
    assert!(sparse.screen("Bash", &empty, || false).is_none());
    Ok(())
}

#[test]
fn close_tools_sorts_and_dedups_before_truncating() -> TestResult {
    // Input order is not sorted: taking before sorting would drop `read`.
    let schemas = ToolSchemas::new(
        ["ready", "readx", "reads", "reap", "read"],
        std::iter::empty::<(String, String)>(),
        std::iter::empty::<(String, String)>(),
    );
    assert_eq!(
        schemas.close_tools("reed"),
        ["read", "reads", "readx", "ready"]
    );
    let duplicated = ToolSchemas::new(
        ["read", "read", "reap"],
        std::iter::empty::<(String, String)>(),
        std::iter::empty::<(String, String)>(),
    );
    assert_eq!(duplicated.close_tools("read"), ["read", "reap"]);
    Ok(())
}

#[test]
fn screen_with_vocabulary_restricts_hints_to_offered_lens_wire_names() -> TestResult {
    let schemas = ToolSchemas::new(
        [READ_TOOL, EDIT_TOOL, SHELL_TOOL],
        [
            (
                READ_TOOL.to_owned(),
                r#"{"type":"object","additionalProperties":false,"required":["path"],"properties":{"path":{"type":"string"}}}"#
                    .to_owned(),
            ),
            (
                EDIT_TOOL.to_owned(),
                r#"{"type":"object","additionalProperties":false,"required":["path","old_text","new_text"],"properties":{"path":{"type":"string"},"old_text":{"type":"string"},"new_text":{"type":"string"}}}"#
                    .to_owned(),
            ),
            (
                SHELL_TOOL.to_owned(),
                r#"{"type":"object","additionalProperties":false,"required":["command"],"properties":{"command":{"type":"string"}}}"#
                    .to_owned(),
            ),
        ],
        std::iter::empty::<(String, String)>(),
    );
    let vocab = crate::tool_lens::LensVocabulary::from_pairs([("read", "Read"), ("edit", "Edit")])?;
    let empty = BoundedToolInput::new(b"{}".to_vec())?;

    // Unadvertised capability on reduced lens must NOT suggest withheld canonical tool.
    assert!(schemas
        .screen_with_vocabulary("Bash", &empty, &vocab, || false)
        .is_none());

    // Alias of an offered tool suggests the lens's wire name (`Read`), not canonical `read`.
    let read_hint = schemas
        .screen_with_vocabulary("read_file", &empty, &vocab, || false)
        .ok_or("expected Read hint")?;
    assert_eq!(read_hint.hint, Hint::UnknownTool);
    assert!(
        read_hint.detail.contains("`Read`"),
        "got: {}",
        read_hint.detail
    );
    assert!(
        !read_hint.detail.contains("`read`"),
        "got: {}",
        read_hint.detail
    );

    // Parameter validation for a wire-named offered tool names the lens's wire tool name.
    let bad_edit = BoundedToolInput::new(br#"{"path":"a.rs","bogus":1}"#.to_vec())?;
    let param_refusal = schemas
        .screen_with_vocabulary("Edit", &bad_edit, &vocab, || true)
        .ok_or("expected parameter refusal for Edit")?;
    assert_eq!(param_refusal.hint, Hint::UnknownParameter);
    assert!(
        param_refusal.detail.contains("Edit takes:"),
        "got: {}",
        param_refusal.detail
    );

    // Reduced canonical-named lens (no renames) must still enforce closed vocabulary.
    let reduced_canonical = crate::tool_lens::LensVocabulary::from_pairs([("read", "read")])?;
    assert!(schemas
        .screen_with_vocabulary("Bash", &empty, &reduced_canonical, || false)
        .is_none());
    assert!(schemas
        .screen_with_vocabulary("edit_file", &empty, &reduced_canonical, || false)
        .is_none());
    let read_only_hint = schemas
        .screen_with_vocabulary("read_file", &empty, &reduced_canonical, || false)
        .ok_or("expected read hint on reduced canonical lens")?;
    assert!(read_only_hint.detail.contains("`read`"));

    // Permission-checked Tier 2 never suggests denied capabilities or leaks schemas.
    let closed = crate::tool_lens::LensVocabulary::from_pairs([
        ("read", "Read"),
        ("edit", "Edit"),
        ("shell", "Bash"),
    ])?
    .with_closed(true);
    let deny_writes = |canonical: &str| canonical == "read";
    let denied_edit = schemas
        .screen_with_policy("edit_file", &empty, &closed, || false, deny_writes)
        .ok_or("closed lens must emit guided refusal")?;
    assert_eq!(denied_edit.hint, Hint::UnknownTool);
    assert!(
        denied_edit.detail.contains("`Read`")
            && !denied_edit.detail.contains("Edit")
            && !denied_edit.detail.contains("Bash")
    );
    assert!(schemas
        .screen_with_policy("Edit", &bad_edit, &closed, || true, deny_writes)
        .is_none());

    // Repeated-key check resolves wire tool names and renders lens wire name.
    let dup_edit = BoundedToolInput::new(br#"{"path":"a.rs","path":"b.rs"}"#.to_vec())?;
    let rep = schemas
        .repeated_with_vocabulary("Edit", &dup_edit, &closed)
        .ok_or("expected repeated key refusal")?;
    assert_eq!(rep.hint, Hint::RepeatedParameter);
    assert!(rep.detail.contains("Edit takes:"), "got: {}", rep.detail);
    Ok(())
}

#[test]
fn repeated_with_policy_and_suggestion_cap_never_leak_or_starve_permitted_tools(
) -> Result<(), Box<dyn std::error::Error>> {
    let schemas = schemas();
    let dup = BoundedToolInput::new(br#"{"path":"a.rs","path":"b.rs"}"#.to_vec())?;
    let closed =
        crate::tool_lens::LensVocabulary::from_pairs([("read", "Read"), ("edit", "Edit")])?
            .with_closed(true);

    // Unadvertised builtin on closed lens gets UnknownTool (UnadvertisedRefused), zero schema leak.
    let unadv = schemas
        .repeated_with_policy(SHELL_TOOL, &dup, &closed, || false, |_| true)
        .ok_or("expected refusal for unadvertised shell")?;
    assert_eq!(unadv.hint, Hint::UnknownTool);
    assert!(!unadv.detail.contains("shell takes:") && unadv.detail.contains("`Read`"));

    // Denied/withheld builtin on open lens gets generic refusal, zero schema leak.
    let open = crate::tool_lens::LensVocabulary::canonical();
    let denied = schemas
        .repeated_with_policy(SHELL_TOOL, &dup, &open, || true, |c| c != SHELL_TOOL)
        .ok_or("expected refusal for withheld shell")?;
    assert_eq!(denied.hint, Hint::RepeatedParameter);
    assert!(!denied.detail.contains("takes:"));

    // Policy filtering runs before MAX_LISTED (4) truncation so denied tools cannot crowd out
    // permitted close matches.
    let many = ToolSchemas::new(
        ["t1", "t2", "t3", "t4", "t5"],
        std::iter::empty::<(String, String)>(),
        std::iter::empty::<(String, String)>(),
    );
    let empty = BoundedToolInput::new(b"{}".to_vec())?;
    let hint = many
        .screen_with_policy("t0", &empty, &open, || false, |c| c == "t5")
        .ok_or("t5 must survive when t1..t4 are denied")?;
    assert!(hint.detail.contains("`t5`") && !hint.detail.contains("`t1`"));

    // Closed openai@1 lens guides retired edit/write/shell/view_image calls to native replacements.
    let openai_schemas = ToolSchemas::new(
        ["read", "apply_patch", "exec_command", "write_stdin"],
        std::iter::empty::<(String, String)>(),
        std::iter::empty::<(String, String)>(),
    );
    let openai_vocab = crate::tool_lens::LensVocabulary::from_pairs([
        ("read", "read"),
        ("apply_patch", "apply_patch"),
        ("exec_command", "exec_command"),
        ("write_stdin", "write_stdin"),
    ])?
    .with_closed(true);
    for (retired, replacement) in [
        ("edit", "`apply_patch`"),
        ("write", "`apply_patch`"),
        ("patch", "`apply_patch`"),
        ("shell", "`exec_command`"),
        ("view_image", "`read`"),
    ] {
        let refusal = openai_schemas
            .screen_with_policy(retired, &empty, &openai_vocab, || false, |_| true)
            .ok_or("closed openai@1 must guide retired canonical call")?;
        assert_eq!(refusal.hint, Hint::UnknownTool);
        assert!(
            refusal.detail.contains(replacement),
            "{retired}: {}",
            refusal.detail
        );
    }

    // Open canonical vocabulary has ZERO drift on case-variant calls (`Read`, `Grep`, `Edit`, `Write`).
    let canonical_all = ToolSchemas::new(
        [
            "read",
            "grep",
            "edit",
            "write",
            "apply_patch",
            "patch",
            "exec_command",
        ],
        std::iter::empty::<(String, String)>(),
        std::iter::empty::<(String, String)>(),
    );
    for (cased, expected) in [
        ("Read", "(did you mean `read`?)"),
        ("Grep", "(did you mean `grep`?)"),
        ("Edit", "(did you mean `edit`?)"),
        ("Write", "(did you mean `write`?)"),
    ] {
        let refusal = canonical_all
            .screen_with_policy(cased, &empty, &open, || false, |_| true)
            .ok_or("canonical case variant must hint its lowercase canonical tool")?;
        assert!(
            refusal.detail.ends_with(expected),
            "{cased} drifted on canonical: {}",
            refusal.detail
        );
    }

    Ok(())
}

#[test]
fn anthropic_and_google_wire_parameter_hints_and_reduced_aliases(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_types::tool_lens::{HostShell, LensId, LensPin, LensVersion};
    let schemas = ToolSchemas::new(
        ["read", "edit", "patch", "shell"],
        [
            ("read".into(), r#"{"type":"object","additionalProperties":false,"properties":{"path":{"type":"string"}},"required":["path"]}"#.into()),
            ("edit".into(), r#"{"type":"object","additionalProperties":false,"properties":{"path":{"type":"string"},"old_text":{"type":"string"},"new_text":{"type":"string"}},"required":["path","old_text","new_text"]}"#.into()),
            ("patch".into(), r#"{"type":"object","additionalProperties":false,"properties":{"ops":{"type":"array"}},"required":["ops"]}"#.into()),
            ("shell".into(), r#"{"type":"object","additionalProperties":false,"properties":{"command":{"type":"string"},"timeout_ms":{"type":"integer"}},"required":["command"]}"#.into()),
        ],
        std::iter::empty::<(String, String)>(),
    );
    let def = |name: &str| grapt_provider::ToolDefinition {
        name: name.into(),
        description: None,
        input_schema: r#"{"type":"object","properties":{}}"#.into(),
        input_format: grapt_provider::ToolInputFormat::Json,
    };
    let empty = BoundedToolInput::new(b"{}".to_vec())?;
    let a_caps = crate::tool_lens::wire_capabilities(
        grapt_provider::ProtocolFamily::AnthropicMessages,
        true,
        false,
        false,
        false,
        true,
    );
    let anth = crate::tool_lens::CompiledLens::compile(
        LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::PosixSh),
        &a_caps,
        ["read", "edit", "shell"].into_iter().map(def).collect(),
    )?;
    let bad = BoundedToolInput::new(br#"{"file_path":"a.rs","bogus":1}"#.to_vec())?;
    let ah = schemas
        .screen_with_policy("Edit", &bad, anth.vocabulary(), || true, |_| true)
        .ok_or("anth Edit")?;
    assert!(
        ah.detail.contains("old_string")
            && ah.detail.contains("new_string")
            && !ah.detail.contains("old_text"),
        "{}",
        ah.detail
    );
    let ae = schemas
        .screen_with_policy(
            "exec_command",
            &empty,
            anth.vocabulary(),
            || false,
            |_| true,
        )
        .ok_or("anth exec")?;
    assert!(ae.detail.contains("`Bash`"), "{}", ae.detail);

    let g_pin = LensPin::new(LensId::Google, LensVersion::V1, HostShell::PosixSh);
    let g_caps = crate::tool_lens::wire_capabilities(
        grapt_provider::ProtocolFamily::GoogleGemini,
        true,
        false,
        false,
        false,
        true,
    );
    let google =
        crate::tool_lens::CompiledLens::compile(g_pin, &g_caps, vec![def("read"), def("edit")])?;
    let gh = schemas
        .screen_with_policy("replace", &bad, google.vocabulary(), || true, |_| true)
        .ok_or("google replace")?;
    assert!(
        gh.detail.contains("old_string")
            && gh.detail.contains("new_string")
            && !gh.detail.contains("old_text"),
        "{}",
        gh.detail
    );
    let g_patch = crate::tool_lens::CompiledLens::compile_with_policy(
        g_pin,
        &g_caps,
        vec![def("read"), def("patch")],
        crate::tool_lens::LensDropPolicy {
            allow_edit_write: false,
            ..crate::tool_lens::LensDropPolicy::allow_all()
        },
    )?;
    let gr = schemas
        .screen_with_policy("replace", &empty, g_patch.vocabulary(), || false, |_| true)
        .ok_or("google patch")?;
    assert!(gr.detail.contains("`patch`"), "{}", gr.detail);
    let cr = schemas
        .screen_with_policy(
            "replace",
            &empty,
            &crate::tool_lens::LensVocabulary::canonical(),
            || false,
            |_| true,
        )
        .ok_or("canonical edit")?;
    assert!(cr.detail.contains("`edit`"), "{}", cr.detail);
    Ok(())
}

#[test]
fn input_is_completed_into_json_only_when_nothing_is_missing() -> TestResult {
    let formed = |raw: &str| -> TestResult<Option<Value>> {
        Ok(lexical::well_formed(raw.as_bytes())
            .as_ref()
            .map(object)
            .transpose()?)
    };
    let kept = serde_json::json!({"a": ["x,}\n"], "b": "\\"});
    assert_eq!(
        formed("{\"a\": [\"x,}\n\",],\"b\":\"\\\\\", }")?,
        Some(kept)
    );
    for unfinished in ["{\"a\": 1", "{\"a\": \"rm -r", "{\"a\": 1}"] {
        assert_eq!(formed(unfinished)?, None, "{unfinished}");
    }
    Ok(())
}

fn google_lens(
    version: grapt_types::tool_lens::LensVersion,
) -> TestResult<crate::tool_lens::CompiledLens> {
    use grapt_types::tool_lens::{HostShell, LensId, LensPin};
    let caps = crate::tool_lens::wire_capabilities(
        grapt_provider::ProtocolFamily::GoogleGemini,
        true,
        false,
        false,
        false,
        true,
    );
    let pin = LensPin::new(LensId::Google, version, HostShell::PosixSh);
    let definition = |name: &str| grapt_provider::ToolDefinition {
        name: name.to_owned(),
        description: None,
        input_schema: r#"{"type":"object","properties":{}}"#.to_owned(),
        input_format: grapt_provider::ToolInputFormat::Json,
    };
    Ok(crate::tool_lens::CompiledLens::compile(
        pin,
        &caps,
        vec![definition("read"), definition("write")],
    )?)
}

#[test]
fn google_repairs_coordinates_before_decoding_and_preserves_create_only() -> TestResult {
    use crate::tool_lens::WireDecodeResult;
    use grapt_types::tool_lens::LensVersion;
    let lens = google_lens(LensVersion::V2)?;
    let decoded = |tool: &str, raw: &str| -> TestResult<WireDecodeResult> {
        let input = BoundedToolInput::new(raw.as_bytes().to_vec())?;
        let (input, _) = extended_schemas().repair_wire(tool, input, lens.vocabulary());
        Ok(lens.vocabulary().decode_wire_input_checked(tool, input))
    };
    let WireDecodeResult::Decoded(read) =
        decoded("read", r#"{"Path":"a","StartLine":2.0,"EndLine":5.0,}"#)?
    else {
        return Err("read".into());
    };
    assert_eq!(
        object(&read)?,
        serde_json::json!({"path":"a","offset":2,"limit":4})
    );
    for raw in [
        r#"{"Path":"a","Content":"b",}"#,
        r#"{"Path":"a","Content":"b","Overwrit":true,}"#,
    ] {
        assert!(matches!(
            decoded("write", raw)?,
            WireDecodeResult::CreateOnly(_)
        ));
    }
    let source = r#"{"z":1.00, "a":18446744073709551617}"#;
    for (overwrite, create_only) in [
        ("", true),
        (r#","Overwrite":false"#, true),
        (r#","Overwrite":true"#, false),
    ] {
        let raw = format!(r#"{{"Path":"a.json","Content":{source}{overwrite}}}"#);
        let input = match decoded(WRITE_TOOL, &raw)? {
            WireDecodeResult::CreateOnly(input) if create_only => input,
            WireDecodeResult::Decoded(input) if !create_only => input,
            _ => return Err("write intent changed".into()),
        };
        let (fixed, change) = extended_schemas().repair(WRITE_TOOL, input);
        assert_eq!(change, Some(Repair::Coercion));
        assert_eq!(
            object(&fixed)?,
            serde_json::json!({"path":"a.json","content":source})
        );
    }
    assert!(matches!(
        decoded(WRITE_TOOL, r#"{"Path":"a.json","Content":{},"content":{}}"#)?,
        WireDecodeResult::Ambiguous(_)
    ));
    assert!(matches!(
        decoded(
            WRITE_TOOL,
            r#"{"Path":"a.json","Content":{},"Overwrite":"true"}"#
        )?,
        WireDecodeResult::Invalid(_)
    ));
    let legacy = google_lens(LensVersion::V1)?;
    let raw = format!(r#"{{"file_path":"a.json","content":{source}}}"#);
    let input = BoundedToolInput::new(raw.into_bytes())?;
    let input = legacy.vocabulary().decode_wire_input(WRITE_TOOL, input);
    let (fixed, change) = extended_schemas().repair(WRITE_TOOL, input);
    assert_eq!(change, Some(Repair::Coercion));
    assert_eq!(object(&fixed)?["content"], source);
    Ok(())
}

#[test]
fn decimal_repair_uses_the_original_digits_and_only_integer_fields() -> TestResult {
    let schemas = schemas();
    let vocabulary = crate::tool_lens::LensVocabulary::canonical();
    for (literal, number) in [
        ("2.00", Some(2_u64)),
        ("9007199254740992.0", Some(1 << 53)),
        ("9007199254740993.0", None),
        ("1.9999999999999999999", None),
        ("2.0000000000000001", None),
        ("2.5", None),
    ] {
        let raw = format!(r#"{{"offset":{literal},"path":"2.0"}}"#);
        let input = BoundedToolInput::new(raw.as_bytes().to_vec())?;
        let (output, repair) = schemas.repair_wire("read", input, &vocabulary);
        assert_eq!(repair, number.map(|_| Repair::Coercion), "{literal}");
        assert_eq!(object(&output)?["offset"].as_u64(), number);
        if number.is_none() {
            assert_eq!(output.as_bytes(), raw.as_bytes());
        }
    }
    for (tool, raw) in [
        ("mcp_example", "{\"offset\":2.0,\"path\":\"x\ny\",}"),
        ("execute", r#"{"code":"x",}"#),
        ("shell", r#"{"command":"ls","timeout_s":2.0}"#),
        ("read", r#"{"offset":1,"offset":2.0}"#),
    ] {
        let input = BoundedToolInput::new(raw.as_bytes().to_vec())?;
        let (output, repair) = schemas.repair_wire(tool, input, &vocabulary);
        assert_eq!(repair, None);
        assert_eq!(output.as_bytes(), raw.as_bytes());
    }
    Ok(())
}

#[test]
fn json_write_preserves_object_source_after_alias_resolution() -> TestResult {
    let schemas = extended_schemas();
    let source = r#"{"z":1, "a":[{"n":1.0,"big":184467440737095516170,"s":"☃\u2603\n\""}]}"#;
    for (path_key, path, content_key, label) in [
        ("path", "config.json", "content", Repair::Coercion),
        ("path", "DIR/DATA.JSON", "content", Repair::Coercion),
        ("file_path", "a.json", "content", Repair::AliasAndCoercion),
        ("file", "a.Json", "text", Repair::AliasAndCoercion),
    ] {
        let raw = format!(r#"{{"{path_key}":"{path}","{content_key}": {source} }}"#);
        let (fixed, change) = schemas.repair(WRITE_TOOL, BoundedToolInput::new(raw.into_bytes())?);
        assert_eq!(change, Some(label));
        assert_eq!(
            object(&fixed)?,
            serde_json::json!({"path":path,"content":source})
        );
    }
    Ok(())
}

#[test]
fn json_write_requires_a_builtin_object_and_a_file_extension() -> TestResult {
    use serde_json::json;
    let extended = extended_schemas();
    let basic = schemas();
    let untouched = |schemas: &ToolSchemas, tool, input: Value| -> TestResult {
        let input = call(&input)?;
        assert_eq!(schemas.repair(tool, input.clone()), (input, None), "{tool}");
        Ok(())
    };
    for path in [
        "a.txt",
        "a.jsonl",
        "a.jsonc",
        "a.json5",
        "a.yaml",
        "noext",
        ".json",
        "/tmp/.json",
        "dir\\.json",
        "dir.json/.",
        "dir.json/",
        "dir.json\\",
    ] {
        untouched(&extended, WRITE_TOOL, json!({"path":path,"content":{}}))?;
    }
    for input in [
        json!({"path":42,"content":{}}),
        json!({"path":"a.json","file_path":"b.json","content":{}}),
        json!({"path":"a.json","content":{},"text":{}}),
        json!({"file":"a.json","file_path":"b.json","content":{}}),
    ] {
        untouched(&extended, WRITE_TOOL, input)?;
    }
    for content in [
        json!([1, 2]),
        json!(42),
        json!(true),
        json!(false),
        Value::Null,
        json!("{}"),
    ] {
        untouched(
            &extended,
            WRITE_TOOL,
            json!({"path":"a.json","content":content}),
        )?;
    }
    for tool in [
        EDIT_TOOL,
        READ_TOOL,
        SHELL_TOOL,
        "mcp_srv__write",
        "plugin_write",
        WRITE_TOOL,
    ] {
        untouched(&basic, tool, json!({"path":"a.json","content":{}}))?;
    }
    Ok(())
}

#[test]
fn json_write_never_collapses_keys_or_exceeds_the_encoded_budget() -> TestResult {
    let schemas = extended_schemas();
    let oversized = format!(
        r#"{{"path":"a.json","content":{{"v":"{}"}}}}"#,
        r#"\""#.repeat(grapt_runtime::TOOL_INPUT_MAX_BYTES / 3)
    );
    for (raw, repeated) in [
        (r#"{"path":"a.json","path":"b.json","content":{}}"#, true),
        (
            r#"{"path":"a.json","content":{"k":[{"a":0,"\u0061":1}]}}"#,
            true,
        ),
        (r#"{"path":"a.json","content":{"x":}}"#, false),
        (r#"{"path":"a.json","content":{"x":1}"#, false),
        (oversized.as_str(), false),
    ] {
        let input = BoundedToolInput::new(raw.as_bytes().to_vec())?;
        let (kept, change) = schemas.repair(WRITE_TOOL, input.clone());
        assert_eq!(change, None);
        assert_eq!(kept.as_bytes(), input.as_bytes());
        assert_eq!(schemas.repeated(WRITE_TOOL, &kept).is_some(), repeated);
    }
    Ok(())
}

#[test]
fn json_write_lenses_never_collapse_duplicates_even_after_invalid_values() -> TestResult {
    use crate::tool_lens::{refusal, WireDecodeResult};
    use grapt_types::tool_lens::LensVersion;
    let v2 = google_lens(LensVersion::V2)?;
    let v1 = google_lens(LensVersion::V1)?;
    let schemas = extended_schemas();
    let deep = format!("{}0{}", "[".repeat(130), "]".repeat(130));
    for first in [r#""\ud800""#, "1e999", &deep, "false"] {
        for (lens, path, content, guarded) in [
            (&v2, "Path", "Content", true),
            (&v1, "file_path", "content", false),
        ] {
            let vocab = lens.vocabulary();
            for fields in [
                format!(r#""{content}":{first},"{content}":"text""#),
                format!(r#""{content}":"text","Overwrite":{first},"Overwrite":true"#),
            ] {
                let raw = format!(r#"{{"{path}":"a.txt",{fields}}}"#);
                let input = BoundedToolInput::new(raw.as_bytes().to_vec())?;
                let (wire, _) = schemas.repair_wire(WRITE_TOOL, input.clone(), vocab);
                match vocab.decode_wire_input_checked(WRITE_TOOL, wire) {
                    WireDecodeResult::Invalid(refusal::WRITE_OBJECT) if guarded => {}
                    WireDecodeResult::Unchanged(kept) if !guarded => assert_eq!(kept, input),
                    _ => return Err(format!("duplicate lost in {raw}").into()),
                }
            }
        }
    }
    Ok(())
}

#[test]
fn json_write_keeps_alias_repairs_when_content_cannot_be_coerced() -> TestResult {
    use serde_json::json;
    let schemas = extended_schemas();
    for (path, content) in [("a.txt", json!({})), ("a.json", json!([1]))] {
        let (fixed, change) = repair_call(
            &schemas,
            WRITE_TOOL,
            json!({"file_path":path,"content":content}),
        )?;
        assert_eq!(change, Some(Repair::Alias));
        assert_eq!(object(&fixed)?, json!({"path":path,"content":content}));
    }
    Ok(())
}

#[test]
fn json_write_preserves_source_after_wire_syntax_repair() -> TestResult {
    let schemas = extended_schemas();
    let raw = br#"{"path":"a.json","content":{"z":1.00, "a":"\u2603",}}"#;
    let input = BoundedToolInput::new(raw.to_vec())?;
    let (wire, syntax) = schemas.repair_wire(
        WRITE_TOOL,
        input,
        &crate::tool_lens::LensVocabulary::canonical(),
    );
    assert_eq!(syntax, Some(Repair::Syntax));
    let (fixed, change) = schemas.repair(WRITE_TOOL, wire);
    assert_eq!(change, Some(Repair::Coercion));
    assert_eq!(object(&fixed)?["content"], r#"{"z":1.00, "a":"\u2603"}"#);
    Ok(())
}
