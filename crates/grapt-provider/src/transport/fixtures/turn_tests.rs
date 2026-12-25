//! Codex sticky routing (x-codex-turn-state) on the wire.
use super::*;

fn codex_for(model_name: &str, turn: &crate::CodexTurn) -> crate::request::ProviderRequest {
    crate::request::ProviderRequest::ChatGptCodex(crate::ChatGptCodexRequest {
        model: model("openai", model_name),
        input: vec![user("Hello").into()],
        prompt_cache_key: None,
        tools: Vec::new(),
        web_search: None,
        tool_choice: None,
        reasoning: Default::default(),
        turn: turn.clone(),
    })
}

fn codex_with(turn: &crate::CodexTurn) -> crate::request::ProviderRequest {
    codex_for(responses_request().model().model().as_str(), turn)
}

pub(super) async fn serve_steps(
    replies: Vec<(u16, &'static str, Vec<u8>)>,
) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap_or_else(|error| panic!("bind: {error}"));
    let port = listener
        .local_addr()
        .unwrap_or_else(|error| panic!("addr: {error}"))
        .port();
    let heads = Arc::new(std::sync::Mutex::new(Vec::new()));
    let heads_w = heads.clone();
    tokio::spawn(async move {
        let mut ordinal = 0usize;
        while let Ok((mut socket, _)) = listener.accept().await {
            let Some((status, extra, body)) = replies.get(ordinal).or_else(|| replies.last())
            else {
                return;
            };
            ordinal += 1;
            let mut buf = Vec::new();
            let mut chunk = [0u8; 2048];
            let header_end = loop {
                match socket.read(&mut chunk).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    }
                }
            };
            let head = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
            let content_len = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while buf.len() - header_end < content_len {
                match socket.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
            if let Ok(mut seen) = heads_w.lock() {
                seen.push(head);
            }
            let reply = format!(
                "HTTP/1.1 {status} OK\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(reply.as_bytes()).await;
            let _ = socket.write_all(body).await;
            let _ = socket.shutdown().await;
        }
    });
    (format!("http://127.0.0.1:{port}"), heads)
}

/// Codex's sticky routing (x-codex-turn-state): the first response of an
/// execution carries the token and later requests of that execution echo it
/// only for the same account and model; model changes, rewind/clear, another
/// execution, another account, and another route never send it.
#[tokio::test]
async fn the_turn_state_token_is_scoped_to_account_model_and_clear() {
    let completed = sse(&[
        r#"{"type":"response.completed","response":{"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}}"#,
    ]);
    let fixture = serve(
        200,
        &[("x-codex-turn-state", "TS_STICKY_TOKEN")],
        vec![completed],
    )
    .await;
    let sent = |fixture: &crate::transport::fixtures::Fixture| {
        fixture
            .head
            .lock()
            .map(|head| head.contains("x-codex-turn-state: ts_sticky_token"))
            .unwrap_or(false)
    };
    #[derive(Debug)]
    struct Clock;
    impl grapt_types::ClockAuthority for Clock {
        fn now(&self) -> grapt_types::Timestamp {
            grapt_types::Timestamp::from_millis(0)
        }
    }
    let (observer, samples) = crate::DispatchObserver::bounded(std::sync::Arc::new(Clock));
    let adapter = adapter(4).with_dispatch(observer);
    let execution = crate::CodexTurn::default();
    let open = |id: &str, request| {
        adapter.open(input(
            id,
            &fixture.base,
            ProtocolFamily::ChatGptCodex,
            request,
        ))
    };
    match open("att_turn_1", codex_with(&execution)).await {
        Ok(open) => drop(drain(open).await),
        Err(error) => panic!("open: {error}"),
    }
    assert!(!sent(&fixture), "first request has no token");
    let first = samples
        .try_next()
        .unwrap_or_else(|error| panic!("first diagnostic: {error}"));
    match open("att_turn_2", codex_with(&execution)).await {
        Ok(open) => drop(drain(open).await),
        Err(error) => panic!("open: {error}"),
    }
    assert!(sent(&fixture), "same account + model echoes token");
    let second = samples
        .try_next()
        .unwrap_or_else(|error| panic!("second diagnostic: {error}"));
    let (Some(first), Some(second)) = (first.request, second.request) else {
        panic!("actual request fingerprints missing");
    };
    assert_eq!(second.compare(&first), crate::RequestDelta::RoutingChanged);

    // Switching models mid-session must never send the prior model's token.
    match open("att_turn_other_model", codex_for("gpt-5-mini", &execution)).await {
        Ok(open) => drop(drain(open).await),
        Err(error) => panic!("open: {error}"),
    }
    assert!(
        !sent(&fixture),
        "switching models must not echo prior model token"
    );

    // Another execution, another account, and public Responses never send it.
    match open("att_turn_3", codex_with(&crate::CodexTurn::default())).await {
        Ok(open) => drop(drain(open).await),
        Err(error) => panic!("open: {error}"),
    }
    assert!(!sent(&fixture), "another execution starts without it");
    let mut other = input(
        "att_turn_4",
        &fixture.base,
        ProtocolFamily::ChatGptCodex,
        codex_with(&execution),
    );
    other.lease = match crate::CredentialLease::issue(
        grapt_types::AccountId::new("other-account").unwrap_or_else(|| panic!("account")),
        other.lease.credential_version().clone(),
        crate::CredentialPlacement::BearerAuthorization,
        grapt_types::Secret::new("different-secret-never-hashed".to_owned()),
    ) {
        Ok(lease) => lease,
        Err(error) => panic!("lease: {error}"),
    };
    match adapter.open(other).await {
        Ok(open) => drop(drain(open).await),
        Err(error) => panic!("open: {error}"),
    }
    assert!(!sent(&fixture), "another account never receives the token");
    match adapter
        .open(input(
            "att_turn_5",
            &fixture.base,
            ProtocolFamily::OpenAiResponses,
            responses_request(),
        ))
        .await
    {
        Ok(open) => drop(drain(open).await),
        Err(error) => panic!("open: {error}"),
    }
    assert!(!sent(&fixture), "the public Responses route never sends it");
}

/// An HTTP 400 rejecting a sent turn-state token clears it and auto-retries
/// ONCE without x-codex-turn-state; if the retry succeeds, the attempt streams
/// cleanly; if the retry also fails, it returns the refusal without looping;
/// and if no turn-state header was sent, no retry occurs.
#[tokio::test]
async fn an_explicit_turn_state_refusal_clears_and_auto_retries_once(
) -> Result<(), crate::CodexError> {
    let rejected_body = br#"{"error":{"code":"invalid_turn_state"}}"#.to_vec();
    let completed = sse(&[
        r#"{"type":"response.completed","response":{"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}}"#,
    ]);

    // 1. 400 invalid_turn_state -> clears token, retries once without header, succeeds & captures fresh token.
    let (base, heads) = serve_steps(vec![
        (
            400,
            "content-type: application/json\r\n",
            rejected_body.clone(),
        ),
        (
            200,
            "content-type: text/event-stream\r\nx-codex-turn-state: TS_FRESH_TOKEN\r\n",
            completed,
        ),
    ])
    .await;
    let adapter = adapter(2);
    let turn = crate::CodexTurn::default();
    let first_input = input(
        "att_retry_succeeds",
        &base,
        ProtocolFamily::ChatGptCodex,
        codex_with(&turn),
    );
    let model_id = first_input.request.model().model().clone();
    let account_id = first_input.lease.account().clone();
    turn.capture(&account_id, &model_id, "TS_STALE_TOKEN").await;
    let opened = adapter.open(first_input).await?;
    assert!(matches!(opened, ProviderOpen::Streaming(_)));
    let _ = drain(opened).await;
    let seen = heads.lock().map(|h| h.clone()).unwrap_or_default();
    assert_eq!(seen.len(), 2, "must auto-retry once");
    assert!(seen[0].contains("x-codex-turn-state: ts_stale_token"));
    assert!(!seen[1].contains("x-codex-turn-state:"));
    assert_eq!(
        turn.header_for(&account_id, &model_id).as_deref(),
        Some("TS_FRESH_TOKEN")
    );

    // 2. 400 invalid_turn_state on both initial and retry -> bounded to 1 retry, no loop, token cleared.
    let (base_fail, heads_fail) = serve_steps(vec![(
        400,
        "content-type: application/json\r\n",
        rejected_body.clone(),
    )])
    .await;
    let fail_turn = crate::CodexTurn::default();
    let fail_input = input(
        "att_retry_fails",
        &base_fail,
        ProtocolFamily::ChatGptCodex,
        codex_with(&fail_turn),
    );
    fail_turn
        .capture(&account_id, &model_id, "TS_STALE_TOKEN")
        .await;
    assert!(matches!(
        adapter.open(fail_input).await?,
        ProviderOpen::Failed(_)
    ));
    let seen = heads_fail.lock().map(|h| h.clone()).unwrap_or_default();
    assert_eq!(seen.len(), 2, "bounded to 1 retry when retry also fails");
    assert!(seen[0].contains("x-codex-turn-state: ts_stale_token"));
    assert!(!seen[1].contains("x-codex-turn-state:"));
    assert!(fail_turn.header_for(&account_id, &model_id).is_none());

    // 3. 400 invalid_turn_state when NO header was sent -> never retries.
    let (base_none, heads_none) = serve_steps(vec![(
        400,
        "content-type: application/json\r\n",
        rejected_body,
    )])
    .await;
    let empty_turn = crate::CodexTurn::default();
    assert!(matches!(
        adapter
            .open(input(
                "att_no_header_no_retry",
                &base_none,
                ProtocolFamily::ChatGptCodex,
                codex_with(&empty_turn),
            ))
            .await?,
        ProviderOpen::Failed(_)
    ));
    let seen = heads_none.lock().map(|h| h.clone()).unwrap_or_default();
    assert_eq!(seen.len(), 1, "must not retry when no turn-state was sent");
    Ok(())
}

/// Explicit clear() and adapter clear_session_routing() (invoked on /rewind)
/// drop the cached sticky-routing token before the next request.
#[tokio::test]
async fn clear_and_session_routing_clear_invalidate_turn_state() -> Result<(), crate::CodexError> {
    let completed = sse(&[
        r#"{"type":"response.completed","response":{"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}}"#,
    ]);
    let fixture = serve(
        200,
        &[("x-codex-turn-state", "TS_STICKY_TOKEN")],
        vec![completed],
    )
    .await;
    let sent = || {
        fixture
            .head
            .lock()
            .map(|head| head.contains("x-codex-turn-state: ts_sticky_token"))
            .unwrap_or(false)
    };
    let adapter = adapter(4);
    let turn = crate::CodexTurn::default();
    drop(
        drain(
            adapter
                .open(input(
                    "att_clr_1",
                    &fixture.base,
                    ProtocolFamily::ChatGptCodex,
                    codex_with(&turn),
                ))
                .await?,
        )
        .await,
    );
    assert!(!sent());
    turn.clear().await;
    drop(
        drain(
            adapter
                .open(input(
                    "att_clr_2",
                    &fixture.base,
                    ProtocolFamily::ChatGptCodex,
                    codex_with(&turn),
                ))
                .await?,
        )
        .await,
    );
    assert!(!sent(), "clear() must drop cached token");

    let session: grapt_types::SessionId = "ses_rewind_routing"
        .parse()
        .unwrap_or_else(|error| panic!("session: {error}"));
    for (id, expect_sent, clear_before) in [
        ("att_sess_1", false, false),
        ("att_sess_2", true, false),
        ("att_sess_3", false, true),
    ] {
        if clear_before {
            adapter.clear_session_routing(&session);
        }
        let staged = adapter.stage_reserved(
            input(
                id,
                &fixture.base,
                ProtocolFamily::ChatGptCodex,
                codex_with(&crate::CodexTurn::for_session(session.clone())),
            ),
            None,
            Some(&session),
            false,
        )?;
        drop(drain(staged.send(None, &mut None, &mut false, &mut false).await).await);
        assert_eq!(sent(), expect_sent, "{id}");
    }
    Ok(())
}
