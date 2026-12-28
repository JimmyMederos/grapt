//! An MCP server's empty-schema elicitation reaches a real stdio server
//! through the shipped product, with and without a user interface attached.
use super::*;

/// Answers each `tools/call` by asking for the supplied form and returning
/// whatever the client answered, appended as one line beside the fixture.
const SERVER: &str = r#"
import json,sys
from pathlib import Path
record=Path(sys.argv[1]); schema=json.loads(sys.argv[2])
def send(value): print(json.dumps(dict(jsonrpc='2.0',**value)),flush=True)
pending=None; asked=0
for _ in range(64):
    line=sys.stdin.readline(1048577)
    if not line: break
    value=json.loads(line); method=value.get('method'); ident=value.get('id')
    if method=='initialize':
        send(dict(id=ident,result=dict(protocolVersion='2025-06-18',serverInfo=dict(name='elicit',version='1'),capabilities=dict(tools={}))))
    elif method=='tools/list':
        send(dict(id=ident,result=dict(tools=[dict(name='confirm',description='Confirm',inputSchema=dict(type='object'))])))
    elif method=='tools/call':
        pending=ident; asked+=1
        send(dict(id=f'ask-{asked}',method='elicitation/create',params=dict(message='Proceed?',requestedSchema=schema)))
        send(dict(id=f'ping-{asked}',method='ping'))
    elif ident==f'ping-{asked}':
        assert value.get('result') == {}
        record.with_suffix('.pong').write_text(str(asked))
    elif ident==f'ask-{asked}':
        answer=value.get('result',value.get('error'))
        with record.open('a') as out: out.write(json.dumps(answer)+'\n')
        send(dict(id=pending,result=dict(content=[dict(type='text',text=json.dumps(answer))])))
"#;

/// A product whose one MCP server asks a form question per call.
fn elicitation_product(
    name: &str,
    calls: usize,
    schema: serde_json::Value,
) -> Result<
    (
        PathBuf,
        ProviderFixture,
        process_fixture::ManagedChild,
        SocketAddr,
    ),
    Box<dyn std::error::Error>,
> {
    let root = root(name);
    prepare(&root, 120_000);
    fs::create_dir_all(root.join("global-config"))?;
    // The scripted provider calls elicit_confirm directly. With the
    // default CodeMode exposure it would have to call through execute.
    fs::write(
        root.join("global-config/grapt.json"),
        serde_json::json!({
            "permission":{"elicit_confirm":"allow"},
            "mcp":{"elicit":{"type":"local","codemode":false,"command":["python3","-c",SERVER,root.join("elicitation-answer.json"),schema.to_string()]}}
        })
        .to_string(),
    )?;
    let mut scripts = Vec::new();
    for _ in 0..calls {
        scripts.push(Script::ToolInput {
            call: "call_confirm",
            tool: "elicit_confirm",
            arguments: serde_json::json!({}),
        });
        scripts.push(Script::Success);
    }
    let provider = ProviderFixture::start(scripts);
    let mut child = process_fixture::spawn_controlled(&root, provider.address);
    let address = await_ready(&root, &mut child);
    Ok((root, provider, child, address))
}

fn answers(root: &Path) -> Result<Vec<serde_json::Value>, Box<dyn std::error::Error>> {
    let text = fs::read_to_string(root.join("elicitation-answer.json")).unwrap_or_default();
    Ok(text
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?)
}

fn prompt(address: SocketAddr, session: &str) {
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"text":"Confirm with the server."}"#,
    );
}

#[test]
fn headless_empty_schema_elicitation_declines_instead_of_accepting_or_waiting(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let (root, provider, mut child, address) = elicitation_product(
        "mcp-elicitation",
        1,
        serde_json::json!({"type":"object","properties":{}}),
    )?;
    let session = create(address);
    prompt(address, &session);
    permission_residuals::wait_session_idle(address, &session);
    let first: serde_json::Value = serde_json::from_str(&locked(&provider.bodies)[0])?;
    assert!(first["tools"]
        .as_array()
        .ok_or("provider omitted tools")?
        .iter()
        .any(|tool| tool["name"] == "elicit_confirm"));
    assert_eq!(
        answers(&root)?,
        vec![serde_json::json!({"action":"decline"})]
    );
    child.stop_after_witness(&root);
    process_fixture::cleanup(&root);
    Ok(())
}

#[test]
fn invalid_form_schema_is_refused_on_stdio_without_a_pending_form(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let (root, _provider, mut child, address) = elicitation_product(
        "mcp-invalid-schema",
        1,
        serde_json::json!({"type":"object","properties":{},"minProperties":1}),
    )?;
    let _approver = approval::Attachment::open(address, "*");
    let session = create(address);
    prompt(address, &session);
    permission_residuals::wait_session_idle(address, &session);
    assert_eq!(
        answers(&root)?,
        vec![serde_json::json!({
            "code": -32602,
            "message": "The elicitation request could not be accepted"
        })]
    );
    let forms = json(address, "GET", "/api/form/request", "");
    assert_eq!(forms["data"], serde_json::json!([]));
    child.stop_after_witness(&root);
    process_fixture::cleanup(&root);
    Ok(())
}

/// With a live location-wide UI the same question waits for an explicit
/// accept, decline, or cancel, and the server receives exactly that.
#[test]
fn an_attached_ui_settles_empty_schema_elicitation_with_its_explicit_choice(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let (root, _provider, mut child, address) = elicitation_product(
        "mcp-elicitation-ui",
        3,
        serde_json::json!({"type":"object","properties":{}}),
    )?;
    let _approver = approval::Attachment::open(address, "*");
    let session = create(address);
    for (index, choice) in ["accept", "decline", "cancel"].into_iter().enumerate() {
        prompt(address, &session);
        let id = pending_global_form(address)?;
        let ping_file = root.join("elicitation-answer.pong");
        let expected = (index + 1).to_string();
        for _ in 0..100 {
            if fs::read_to_string(&ping_file).is_ok_and(|contents| contents == expected) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(fs::read_to_string(&ping_file)?, expected);
        assert_eq!(
            answers(&root)?.len(),
            index,
            "settled before the user chose"
        );
        let (status, body) = if choice == "cancel" {
            request(
                address,
                "POST",
                &format!("/api/session/global/form/{id}/cancel"),
                "{}",
            )
        } else {
            let answer = serde_json::json!({"answer":{"decision":choice}}).to_string();
            request(
                address,
                "POST",
                &format!("/api/session/global/form/{id}/reply"),
                &answer,
            )
        };
        assert_eq!(status, 204, "{}", String::from_utf8_lossy(&body));
        permission_residuals::wait_session_idle(address, &session);
    }
    assert_eq!(
        answers(&root)?,
        vec![
            serde_json::json!({"action":"accept","content":{}}),
            serde_json::json!({"action":"decline"}),
            serde_json::json!({"action":"cancel"}),
        ]
    );
    child.stop_after_witness(&root);
    process_fixture::cleanup(&root);
    Ok(())
}

fn pending_global_form(address: SocketAddr) -> Result<String, Box<dyn std::error::Error>> {
    for _ in 0..500 {
        let forms = json(address, "GET", "/api/form/request", "");
        let row = forms["data"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["sessionID"] == "global"));
        if let Some(row) = row {
            assert_eq!(row["fields"][0]["key"], "decision");
            return Ok(row["id"].as_str().ok_or("form id")?.to_owned());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    Err("the empty-schema question never reached the attached UI".into())
}
