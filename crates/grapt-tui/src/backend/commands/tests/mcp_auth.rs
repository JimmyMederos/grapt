use super::*;
use crate::backend::CommandId;

pub(super) fn handles(operation: Operation) -> bool {
    matches!(
        operation,
        Operation::Mcp(McpOperation::Auth)
            | Operation::Mcp(McpOperation::Configuration)
            | Operation::Mcp(McpOperation::Reconnect)
            | Operation::Mcp(McpOperation::Approval)
    )
}

pub(super) fn response(
    peer: &mut Peer,
    request: &WireRequest,
) -> Result<WireResponse, TransportError> {
    if request.operation() != Operation::Mcp(McpOperation::Auth) {
        return configuration_response(peer, request);
    }
    if let Some(socket) = &mut peer.auth_socket {
        return socket.call(request);
    }
    let directory = request
        .query()
        .iter()
        .find(|(key, _)| key == "location[directory]")
        .map(|(_, value)| value.as_str());
    if peer.session_behavior.nested_session
        && directory.is_some_and(|value| value != "/work/project-a/nested")
    {
        return Ok(WireResponse {
            status: 400,
            body: grapt_client::wire::encode_invalid_request(
                "MCP catalog location differs from its Session",
            )
            .map_err(|_| TransportError::NotConnected)?,
        });
    }
    assert_eq!(request.path(), "/api/mcp/docs%2Fserver/auth");
    let body: serde_json::Value =
        serde_json::from_slice(request.body().ok_or(TransportError::NotConnected)?)
            .map_err(|_| TransportError::NotConnected)?;
    peer.auth.push(body.clone());
    peer.auth_sessions.push(
        request
            .query()
            .iter()
            .find(|(name, _)| name == "session")
            .map(|(_, value)| value.clone()),
    );
    let response = match body["action"].as_str() {
        Some("login") => {
            serde_json::json!({"state":"awaiting_browser","login_id":"mcl_browser","authorization_url":"https://example.invalid/authorize?state=browser-only"})
        }
        Some("status") => {
            assert_eq!(body["login_id"], "mcl_browser");
            serde_json::json!({"state":"signed_in","login_id":"mcl_browser","authorization_url":null})
        }
        Some("logout") => {
            serde_json::json!({"state":"signed_out","login_id":null,"authorization_url":null})
        }
        _ => return Err(TransportError::NotConnected),
    };
    Ok(WireResponse {
        status: 200,
        body: serde_json::to_vec(&response).map_err(|_| TransportError::NotConnected)?,
    })
}

#[test]
fn sign_in_uses_the_current_session_config_and_does_not_reuse_another_sessions_attempt(
) -> TestResult {
    let mut client = prepared(true)?;
    let session = client.selected().ok_or("saved session")?.clone();
    client.peer_mut().session_behavior.nested_session = true;
    client.resume_session(&session)?;
    assert_eq!(
        client.project().ok_or("project")?.worktree,
        "/work/project-a"
    );
    let first = client
        .selected()
        .ok_or("first session")?
        .spelled()
        .to_owned();
    for command in ["/mcp", "/mcps"] {
        run(&mut client, command)?;
        let query = client.peer_mut().mcp_queries.last().ok_or("MCP query")?;
        assert_eq!(query.as_slice(), &[("session".to_owned(), first.clone())]);
    }
    assert!(run(&mut client, "/mcp login docs/server")?.consume);
    let second = client.create_session()?.spelled().to_owned();
    assert_ne!(first, second);
    assert!(run(&mut client, "/mcp login docs/server")?.consume);
    assert!(run(&mut client, "/mcp login docs/server")?.consume);
    let peer = client.peer_mut();
    assert_eq!(
        peer.auth_sessions,
        [Some(first), Some(second.clone()), Some(second)]
    );
    let actions: Vec<_> = peer
        .auth
        .iter()
        .filter_map(|body| body["action"].as_str())
        .collect();
    assert_eq!(actions, ["login", "login", "status"]);
    Ok(())
}

#[test]
fn an_expired_login_can_restart_while_other_refusals_keep_its_identity() -> TestResult {
    use std::net::TcpListener;

    let mut client = prepared(true)?;
    assert!(run(&mut client, "/mcp login docs/server")?.consume);
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let unrelated = "MCP policy refused: unknown sign-in attempt";
    let expired = "MCP authentication failed: unknown sign-in attempt";
    let server = std::thread::spawn(move || -> Result<(), String> {
        let invalid =
            |message| serde_json::json!({"_tag": "InvalidRequestError", "message": message});
        let policy = serde_json::json!({
            "_tag": "InvalidRequestError", "message": expired, "kind": "policy"
        });
        let null_field = serde_json::json!({
            "_tag": "InvalidRequestError", "message": expired, "field": null
        });
        let restart = serde_json::json!({
            "state": "awaiting_browser", "login_id": "mcl_restarted",
            "authorization_url": "https://example.invalid/authorize"
        });
        for (status, response, expected_request) in [
            (503, serde_json::Value::Null, "status"),
            (400, invalid(unrelated), "status"),
            (400, policy, "status"),
            (400, null_field, "status"),
            (400, invalid(expired), "status"),
            (200, restart, "login"),
        ] {
            let body = serde_json::to_vec(&response).map_err(|error| error.to_string())?;
            let request = serve_auth_response(&listener, status, &body, || Ok(()))?;
            let request: serde_json::Value =
                serde_json::from_slice(&request).map_err(|error| error.to_string())?;
            assert_eq!(request["action"], expected_request);
            if expected_request == "status" {
                assert_eq!(request["login_id"], "mcl_browser");
            } else {
                assert!(request.get("login_id").is_none());
            }
        }
        Ok(())
    });
    client.peer_mut().auth_socket = Some(grapt_client::HttpConnection::attach(
        address,
        grapt_client::BasicCredential::new("operator", "fixture")?,
        Bounds::PRODUCTION,
    ));
    let mut submissions = crate::backend::first_prompt::Submissions::default();
    for expected in ["503", unrelated, expired, expired, "start again"] {
        submissions.submit(
            &mut client,
            "/mcp login docs/server".into(),
            false,
            CommandId::TEST,
        );
        let refusal = settle_operator(&mut client, &mut submissions)?;
        assert!(!refusal.consume);
        assert!(refusal.notice.contains(expected), "{}", refusal.notice);
    }
    submissions.submit(
        &mut client,
        "/mcp login docs/server".into(),
        false,
        CommandId::TEST,
    );
    let restarted = settle_operator(&mut client, &mut submissions)?;
    assert!(restarted.consume && matches!(restarted.view, Some(View::Text(_))));
    server.join().map_err(|_| "operator fixture panicked")??;
    Ok(())
}

#[test]
fn a_pending_browser_setup_allows_interrupts_and_finishes_on_a_later_pump() -> TestResult {
    use std::{net::TcpListener, sync::mpsc, time::Duration};
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let (release, wait) = mpsc::sync_channel(1);
    let server = std::thread::spawn(move || {
        let body = br#"{"state":"awaiting_browser","login_id":"mcl_browser","authorization_url":"https://example.invalid/authorize"}"#;
        serve_auth_response(&listener, 200, body, || {
            wait.recv_timeout(Duration::from_secs(5))
                .map_err(|error| error.to_string())
        })
    });
    let mut client = prepared(true)?;
    client.peer_mut().auth_socket = Some(grapt_client::HttpConnection::attach(
        address,
        grapt_client::BasicCredential::new("operator", "fixture")?,
        Bounds::PRODUCTION,
    ));
    let mut submissions = crate::backend::first_prompt::Submissions::default();
    let started = submissions.submit(
        &mut client,
        "/mcp login docs/server".into(),
        false,
        CommandId::TEST,
    );
    assert!(started.notice.contains("in progress"));
    assert!(submissions.advance(&mut client).is_none());
    client.interrupt()?;
    assert!(client
        .peer_mut()
        .calls
        .contains(&Operation::Session(SessionOperation::Interrupt)));
    release.send(())?;
    let done = settle_operator(&mut client, &mut submissions)?;
    assert!(done.consume && matches!(done.view, Some(View::Text(_))));
    server.join().map_err(|_| "operator fixture panicked")??;
    Ok(())
}

fn settle_operator(
    client: &mut Client<Peer>,
    submissions: &mut crate::backend::first_prompt::Submissions,
) -> TestResult<Completion> {
    for _ in 0..1000 {
        if submissions.advance(client).is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    submissions
        .command
        .take()
        .map(|(_, done)| done)
        .ok_or_else(|| "operator completion missing".into())
}

pub(super) fn configuration_response(
    peer: &mut Peer,
    request: &WireRequest,
) -> Result<WireResponse, TransportError> {
    if request.operation() == Operation::Mcp(McpOperation::Approval) {
        return Ok(WireResponse { status: 200, body: serde_json::to_vec(&serde_json::json!({
            "fingerprint":"a".repeat(64), "source":"/work/project-a/grapt.jsonc",
            "directory":"/work/project-a/nested", "description":"python3 server.py", "approved":false
        })).map_err(|_| TransportError::NotConnected)? });
    }
    peer.mcp_queries.push(request.query().to_vec());
    let body = request
        .body()
        .map(serde_json::from_slice)
        .transpose()
        .map_err(|_| TransportError::NotConnected)?
        .unwrap_or(serde_json::Value::Null);
    peer.auth.push(body);
    Ok(WireResponse {
        status: peer.next_auth_status.take().unwrap_or(204),
        body: Vec::new(),
    })
}

fn serve_auth_response(
    listener: &std::net::TcpListener,
    status: u16,
    body: &[u8],
    before_reply: impl FnOnce() -> Result<(), String>,
) -> Result<Vec<u8>, String> {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        time::Duration,
    };
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let mut socket = None;
    for _ in 0..1000 {
        match listener.accept() {
            Ok((accepted, _)) => {
                socket = Some(accepted);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5))
            }
            Err(error) => return Err(error.to_string()),
        }
    }
    let mut socket = socket.ok_or("operator request did not connect")?;
    socket.set_nonblocking(false).map_err(|e| e.to_string())?;
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    socket
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    let mut reader = BufReader::new((&mut socket).take(32 * 1024));
    let mut line = String::new();
    let mut length = 0;
    loop {
        if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            return Err("operator request head incomplete".into());
        }
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse::<usize>().map_err(|e| e.to_string())?;
            }
        }
        line.clear();
    }
    if length > 4096 {
        return Err("operator request body bound".into());
    }
    let mut request = vec![0; length];
    reader.read_exact(&mut request).map_err(|e| e.to_string())?;
    before_reply()?;
    write!(
        socket,
        "HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .map_err(|e| e.to_string())?;
    socket.write_all(body).map_err(|e| e.to_string())?;
    Ok(request)
}

#[test]
fn mcp_actions_refresh_after_success_and_do_not_replay_a_failed_change() -> TestResult {
    let mut client = prepared(true)?;
    let session = client.selected().ok_or("session")?.spelled().to_owned();
    for (action, operation) in [
        ("disable", Operation::Mcp(McpOperation::Configuration)),
        ("enable", Operation::Mcp(McpOperation::Configuration)),
        ("reconnect", Operation::Mcp(McpOperation::Reconnect)),
    ] {
        client.peer_mut().calls.clear();
        client.peer_mut().mcp_queries.clear();
        let done = run(&mut client, &format!("/mcp {action} docs/server"))?;
        assert!(done.consume);
        assert!(!client.mcp_auth_pending());
        assert_eq!(
            client.peer_mut().calls,
            [operation, Operation::Mcp(McpOperation::Inspect)]
        );
        for query in &client.peer_mut().mcp_queries {
            assert!(query
                .iter()
                .any(|(key, value)| key == "session" && value == &session));
            assert!(!query.iter().any(|(key, _)| key == "location[directory]"));
        }
        let body = client.peer_mut().auth.last().ok_or("change body")?;
        match action {
            "enable" => assert_eq!(
                body,
                &serde_json::json!({"action":"set_enabled","enabled":true})
            ),
            "disable" => assert_eq!(
                body,
                &serde_json::json!({"action":"set_enabled","enabled":false})
            ),
            _ => assert!(body.is_null()),
        }
    }
    client.peer_mut().calls.clear();
    client.peer_mut().next_auth_status = Some(503);
    let done = run(&mut client, "/mcp disable docs/server")?;
    assert!(!done.consume);
    assert!(!client.mcp_auth_pending());
    assert_eq!(
        client.peer_mut().calls,
        [Operation::Mcp(McpOperation::Configuration)]
    );
    assert!(!done.notice.is_empty());
    Ok(())
}

#[test]
fn project_mcp_approval_requires_a_preview_again_after_failure_or_session_switch() -> TestResult {
    let mut client = prepared(true)?;
    client.peer_mut().calls.clear();
    let preview = run(&mut client, "/mcp approve docs/server")?;
    assert!(preview.consume);
    assert_eq!(
        client.peer_mut().calls,
        [Operation::Mcp(McpOperation::Approval)]
    );
    assert!(client.peer_mut().auth.is_empty());
    client.peer_mut().calls.clear();
    client.peer_mut().next_auth_status = Some(400);
    let failed = run(&mut client, "/mcp approve docs/server")?;
    assert!(!failed.consume);
    assert_eq!(
        client.peer_mut().calls,
        [Operation::Mcp(McpOperation::Configuration)]
    );
    assert_eq!(
        client.peer_mut().auth.last().ok_or("approval")?,
        &serde_json::json!({"action":"approve_project","fingerprint":"a".repeat(64)})
    );
    client.peer_mut().calls.clear();
    run(&mut client, "/mcp approve docs/server")?;
    assert_eq!(
        client.peer_mut().calls,
        [Operation::Mcp(McpOperation::Approval)]
    );
    client.create_session()?;
    client.peer_mut().calls.clear();
    run(&mut client, "/mcp approve docs/server")?;
    assert_eq!(
        client.peer_mut().calls,
        [Operation::Mcp(McpOperation::Approval)]
    );
    client.peer_mut().calls.clear();
    assert!(run(&mut client, "/mcp approve docs/server")?.consume);
    assert_eq!(
        client.peer_mut().calls,
        [
            Operation::Mcp(McpOperation::Configuration),
            Operation::Mcp(McpOperation::Inspect)
        ]
    );
    client.peer_mut().calls.clear();
    assert!(run(&mut client, "/mcp revoke docs/server")?.consume);
    assert_eq!(
        client.peer_mut().auth.last().ok_or("revoke")?,
        &serde_json::json!({"action":"revoke_project_approval"})
    );
    Ok(())
}
