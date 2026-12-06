//! An MCP server's empty-schema elicitation reaches a real stdio server
//! through the shipped product, with no user interface attached.
use super::*;

/// Answers `tools/call` by asking for an empty-schema form and returning
/// whatever the client answered, recorded beside the fixture.
const SERVER: &str = r#"
import json,sys
from pathlib import Path
record=Path(sys.argv[1])
def send(value): print(json.dumps(dict(jsonrpc='2.0',**value)),flush=True)
pending=None
for _ in range(64):
    line=sys.stdin.readline(1048577)
    if not line: break
    value=json.loads(line); method=value.get('method'); ident=value.get('id')
    if method=='initialize':
        send(dict(id=ident,result=dict(protocolVersion='2025-06-18',serverInfo=dict(name='elicit',version='1'),capabilities=dict(tools={}))))
    elif method=='tools/list':
        send(dict(id=ident,result=dict(tools=[dict(name='confirm',description='Confirm',inputSchema=dict(type='object'))])))
    elif method=='tools/call':
        pending=ident
        send(dict(id='ask-1',method='elicitation/create',params=dict(message='Proceed?',requestedSchema=dict(type='object',properties={}))))
    elif ident=='ask-1':
        answer=value.get('result',value.get('error'))
        record.write_text(json.dumps(answer))
        send(dict(id=pending,result=dict(content=[dict(type='text',text=json.dumps(answer))])))
"#;

#[test]
fn headless_empty_schema_elicitation_declines_instead_of_accepting_or_waiting(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("mcp-elicitation");
    prepare(&root, 120_000);
    let record = root.join("elicitation-answer.json");
    fs::create_dir_all(root.join("global-config"))?;
    fs::write(
        root.join("global-config/grapt.json"),
        serde_json::json!({
            "permission":{"elicit_confirm":"allow"},
            "mcp":{"elicit":{"type":"local","command":["python3","-c",SERVER,record]}}
        })
        .to_string(),
    )?;
    let provider = ProviderFixture::start(vec![
        Script::ToolInput {
            call: "call_confirm",
            tool: "elicit_confirm",
            arguments: serde_json::json!({}),
        },
        Script::Success,
    ]);
    let mut child = process_fixture::spawn_controlled(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"text":"Confirm with the server."}"#,
    );
    permission_residuals::wait_session_idle(address, &session);
    let answer: serde_json::Value = serde_json::from_slice(&fs::read(&record)?)?;
    assert_eq!(answer, serde_json::json!({"action":"decline"}));
    child.stop_after_witness(&root);
    process_fixture::cleanup(&root);
    Ok(())
}
