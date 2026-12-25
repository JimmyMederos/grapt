//! Exercise the production composition caller, not only its opener helper.
use super::*;

#[test]
fn selected_secondary_account_crosses_production_composition_and_restart(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("secondary-account");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 120_000);
    prepare_secondary_account(&root)?;
    let provider =
        ProviderFixture::start(vec![Script::CompatibleSuccess, Script::CompatibleSuccess]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    select_secondary_model_and_agent(address, &session);
    let path = format!("/api/session/{session}/prompt");
    let prompt =
        r#"{"id":"msg_secondary_first","text":"hello secondary","delivery":"queue","resume":true}"#;
    json(address, "POST", &path, prompt);
    permission_residuals::wait_session_idle(address, &session);
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        1,
        "selected account never dispatched"
    );
    let (message_path, fetched) = assert_secondary_account_history(address, &session)?;
    assert_secondary_account_request(&provider)?;

    child.stop_after_witness(&root);
    drop(child);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    assert_eq!(json(address, "GET", &message_path, ""), fetched);
    json(address, "POST", &path, prompt);
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        1,
        "completed input resurrected on restart"
    );
    json(
        address,
        "POST",
        &path,
        r#"{"id":"msg_secondary_second","text":"continue secondary","delivery":"queue","resume":true}"#,
    );
    permission_residuals::wait_session_idle(address, &session);
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        2,
        "persisted selection lost on restart"
    );
    let body: serde_json::Value = serde_json::from_str(&locked(&provider.bodies)[1])?;
    assert_eq!(body["model"], "vendor-model-a");
    assert!(
        body["messages"]
            .to_string()
            .contains("Secondary account reached."),
        "durable compatible history lost"
    );
    Ok(())
}

/// A signed-out fallback account named by `fallback_chain` neither stops the
/// start nor the primary's turns, and the server log names it with recovery.
#[test]
fn a_signed_out_fallback_account_leaves_the_primary_serving(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("unbound-fallback-account");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 120_000);
    prepare_secondary_account(&root)?;
    let mut config: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("grapt.jsonc"))?)?;
    config["fallback_chain"] =
        serde_json::json!([{"provider":"openrouter", "model":"vendor-model-a"}]);
    fs::write(root.join("grapt.jsonc"), serde_json::to_vec(&config)?)?;
    fs::remove_file(root.join("openrouter.credential"))?;
    let provider = ProviderFixture::start(vec![Script::Success]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"id":"msg_unbound_fallback","text":"hello","delivery":"queue","resume":true}"#,
    );
    permission_residuals::wait_session_idle(address, &session);
    let body: serde_json::Value = serde_json::from_str(&locked(&provider.bodies)[0])?;
    assert_eq!(body["model"], "gpt-live");
    child.stop_after_witness(&root);
    let mut logged = String::new();
    for entry in fs::read_dir(&root)? {
        let path = entry?.path();
        if path.to_string_lossy().contains("product-stderr-") {
            logged.push_str(&fs::read_to_string(path)?);
        }
    }
    assert!(
        logged.contains("the openrouter connection is not available")
            && logged.contains("grapt login"),
        "the skipped account was not named: {logged}"
    );
    Ok(())
}

pub(super) fn prepare_secondary_account(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let mut config: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("grapt.jsonc"))?)?;
    config["catalog"] = serde_json::json!({"source":"models.dev-chatgpt"});
    config["provider"]["accounts"] = serde_json::json!([{
        "id":"openrouter", "route":"route-secondary", "account":"account-b",
        "credential_version":"credential-b1", "policy_version":"live-policy-v1",
        "protocol_family":"openai-compatible", "endpoint":"https://openrouter.ai/api/v1",
        "credential":"openrouter.credential", "discovery":"openrouter-account-models.json"
    }]);
    fs::write(root.join("grapt.jsonc"), serde_json::to_vec(&config)?)?;
    fs::write(root.join("openrouter.credential"), "secondary-secret")?;
    let mut catalog = serde_json::Map::new();
    for (provider, model) in [("openai", "gpt-live"), ("openrouter", "vendor-model-a")] {
        catalog.insert(
            provider.to_owned(),
            serde_json::json!({
                "id":provider,"name":provider,"npm":"@ai-sdk/openai",
                "models":{model:{"id":model,"name":model,"family":"gpt-5",
                    "tool_call":true,"modalities":{"input":["text"],"output":["text"]},
                    "limit":{"output":32000}}}
            }),
        );
        let discovery = if provider == "openai" {
            "account-models.json"
        } else {
            "openrouter-account-models.json"
        };
        fs::write(
            root.join(discovery),
            serde_json::to_vec(&serde_json::json!({
                "models":[{"slug":model,"visibility":"list","context_window":128000,
                    "supported_reasoning_levels":[]}]
            }))?,
        )?;
    }
    fs::write(
        root.join("model-catalog.json"),
        serde_json::to_vec(&catalog)?,
    )?;
    Ok(())
}

fn select_secondary_model_and_agent(address: SocketAddr, session: &str) {
    let (events, connected) = event_stream(address);
    let (status, response) = request(
        address,
        "POST",
        &format!("/api/session/{session}/model"),
        r#"{"model":{"providerID":"openrouter","id":"vendor-model-a"}}"#,
    );
    assert_eq!(
        status,
        204,
        "selection refused: {}",
        String::from_utf8_lossy(&response)
    );
    let selected = collect(events, connected, "session.model.selected");
    assert!(selected.contains("vendor-model-a"));
    let selected_seq = durable_seq(&selected, "session.model.selected");
    assert!(selected_seq > 0);
    let (events, connected) = event_stream(address);
    assert_eq!(
        request(
            address,
            "POST",
            &format!("/api/session/{session}/model"),
            r#"{"model":{"providerID":"openrouter","id":"vendor-model-a"}}"#
        )
        .0,
        204
    );
    assert_eq!(
        request(
            address,
            "POST",
            &format!("/api/session/{session}/agent"),
            r#"{"agent":"agt_dogfood_allow"}"#
        )
        .0,
        204
    );
    let agent = collect(events, connected, "session.agent.selected");
    assert!(
        !agent.contains("session.model.selected"),
        "unchanged model published a duplicate"
    );
    assert_eq!(
        durable_seq(&agent, "session.agent.selected"),
        selected_seq + 1
    );
}

fn assert_secondary_account_history(
    address: SocketAddr,
    session: &str,
) -> Result<(String, serde_json::Value), Box<dyn std::error::Error>> {
    let messages = json(
        address,
        "GET",
        &format!("/api/session/{session}/message?order=asc"),
        "",
    );
    assert!(
        messages.to_string().contains("Secondary account reached."),
        "compatible result lost: {messages}"
    );
    let assistant = &messages["data"][1];
    assert_eq!(assistant["model"]["providerID"], "openrouter");
    assert_eq!(
        assistant["observedUsage"],
        serde_json::json!({
            "inputTotal":12,"output":4,"total":16
        })
    );
    assert!(assistant.get("tokens").is_none());
    let message_id = assistant["id"]
        .as_str()
        .ok_or("assistant identity missing")?;
    let message_path = format!("/api/session/{session}/message/{message_id}");
    let fetched = json(address, "GET", &message_path, "");
    assert_eq!(fetched["data"], *assistant);
    let user = json(
        address,
        "GET",
        &format!("/api/session/{session}/message/msg_secondary_first"),
        "",
    );
    assert_eq!(user["data"], messages["data"][0]);
    let foreign = create(address);
    for (owner, id, tag) in [
        (foreign.as_str(), message_id, "MessageNotFoundError"),
        (session, "msg_missing", "MessageNotFoundError"),
        ("ses_missing", message_id, "SessionNotFoundError"),
    ] {
        let (status, bytes) = request(
            address,
            "GET",
            &format!("/api/session/{owner}/message/{id}"),
            "",
        );
        assert_eq!(status, 404);
        let error: serde_json::Value = serde_json::from_slice(&bytes)?;
        assert_eq!(error["_tag"], tag);
        assert_eq!(error["sessionID"], owner);
        if tag == "MessageNotFoundError" {
            assert_eq!(error["messageID"], id);
        }
    }
    Ok((message_path, fetched))
}

fn assert_secondary_account_request(
    provider: &ProviderFixture,
) -> Result<(), Box<dyn std::error::Error>> {
    let heads = locked(&provider.heads);
    assert!(heads[0]
        .to_ascii_lowercase()
        .contains("authorization: bearer secondary-secret"));
    assert!(!heads[0].contains("provider-secret"));
    drop(heads);
    let bodies = locked(&provider.bodies);
    let body: serde_json::Value = serde_json::from_str(&bodies[0])?;
    assert_eq!(body["model"], "vendor-model-a");
    assert!(
        body["messages"].is_array(),
        "primary protocol used for secondary selection"
    );
    assert!(body.get("input").is_none());
    drop(bodies);
    Ok(())
}

#[test]
fn legacy_openai_launch_selection_is_stored_and_issued_through_chatgpt(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("chatgpt-launch-alias");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 120_000);
    let mut config: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("grapt.jsonc"))?)?;
    config["provider"]["id"] = serde_json::json!("chatgpt");
    config["provider"]["catalog_provider"] = serde_json::json!("openai");
    fs::write(root.join("grapt.jsonc"), serde_json::to_vec(&config)?)?;
    let provider = ProviderFixture::start(vec![Script::Success]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let (status, bytes) = request(
        address,
        "POST",
        "/api/session",
        &serde_json::json!({
            "id": "ses_chatgpt_alias", "model": {"providerID": "openai", "id": "gpt-live"},
            "location": {"directory": root}
        })
        .to_string(),
    );
    assert_eq!(
        status,
        200,
        "launch refused: {}",
        String::from_utf8_lossy(&bytes)
    );
    let created: serde_json::Value = serde_json::from_slice(&bytes)?;
    assert_eq!(created["data"]["model"]["providerID"], "chatgpt");
    let session = "ses_chatgpt_alias";
    for (method, route) in [("POST", "model"), ("PUT", "subagent-model")] {
        let (status, bytes) = request(
            address,
            method,
            &format!("/api/session/{session}/{route}"),
            r#"{"model":{"providerID":"openai","id":"gpt-live"}}"#,
        );
        assert_eq!(
            status,
            204,
            "{route} refused: {}",
            String::from_utf8_lossy(&bytes)
        );
    }
    assert_eq!(
        json(
            address,
            "GET",
            &format!("/api/session/{session}/subagent-model"),
            ""
        )["data"]["providerID"],
        "chatgpt"
    );
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"id":"msg_chatgpt_alias","text":"use the selected subscription","delivery":"queue"}"#,
    );
    permission_residuals::wait_session_idle(address, session);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    let messages = json(
        address,
        "GET",
        &format!("/api/session/{session}/message?order=asc"),
        "",
    );
    assert_eq!(messages["data"][1]["model"]["providerID"], "chatgpt");
    child.stop_after_witness(&root);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    assert_eq!(
        json(address, "GET", &format!("/api/session/{session}"), "")["data"]["model"]["providerID"],
        "chatgpt"
    );
    Ok(())
}

#[test]
fn a_fetched_openai_catalog_refresh_reaches_the_api_key_alongside_chatgpt(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_connections::catalog::refresh::{Answer, Cached, Source};
    use serde_json::{json as value, Value};

    let _journey = process_journey_custody();
    let root = root("dual-openai-refresh");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 120_000);
    let config_path = root.join("grapt.jsonc");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path)?)?;
    config["provider"]["id"] = value!("chatgpt");
    config["provider"]["catalog_provider"] = value!("openai");
    config["provider"]["protocol_family"] = value!("chatgpt-codex");
    config["provider"]["accounts"] = value!([{
        "id":"openai", "catalog_provider":"openai", "route":"api-key-route", "account":"api-key-account",
        "credential_version":"fixture-v1", "policy_version":"fixture-v1",
        "protocol_family":"openai-responses", "endpoint":"https://api.openai.com/v1",
        "credential":"openai.credential", "discovery":"openai-key-models.json"
    }]);
    fs::write(config_path, config.to_string())?;
    fs::write(root.join("openai.credential"), "fixture-openai-key")?;
    fs::write(
        root.join("openai-key-models.json"),
        br#"{"data":[{"id":"gpt-refresh-fixture"}]}"#,
    )?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let cache = runtime.block_on(async {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let source = Source::loopback(listener.local_addr()?.port(), 64 * 1024)?;
        let serve = async {
            let (mut socket, _) = listener.accept().await?;
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
                request.push(socket.read_u8().await?);
            }
            assert!(request.starts_with(b"GET /api.json HTTP/1.1\r\n"));
            let body = r#"{"openai":{"id":"openai","models":{"gpt-refresh-fixture":{"id":"gpt-refresh-fixture","name":"Refreshed model","family":"gpt-5","tool_call":true,"modalities":{"input":["text"],"output":["text"]},"limit":{"context":123456,"output":8192}}}}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await?;
            Ok::<_, std::io::Error>(())
        };
        let (served, answer) = tokio::join!(serve, source.fetch(None));
        served?;
        let Answer::Body { bytes, etag } = answer? else {
            return Err("the catalog fixture did not return a body".into());
        };
        Ok::<_, Box<dyn std::error::Error>>(Cached::fetched(&bytes, etag.as_deref(), 1)?)
    })?;
    cache.write(&root)?;

    let provider = ProviderFixture::start(Vec::new());
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let models = json(address, "GET", "/api/model", "");
    let rows = models["data"].as_array().ok_or("model list missing")?;
    assert!(rows
        .iter()
        .any(|row| row["providerID"] == "chatgpt" && row["id"] == "gpt-live"));
    let refreshed = rows
        .iter()
        .find(|row| row["providerID"] == "openai" && row["id"] == "gpt-refresh-fixture")
        .ok_or("refreshed OpenAI API key model missing")?;
    assert_eq!(refreshed["limit"]["context"], 123456);
    child.stop_after_witness(&root);
    Ok(())
}
