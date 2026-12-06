//! A local compatible provider supplies its own bounded context metadata.
use super::*;

fn configure(root: &Path, context: Option<u64>) -> Result<(), Box<dyn std::error::Error>> {
    let path = root.join("grapt.jsonc");
    let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
    config
        .as_object_mut()
        .ok_or("fixture config")?
        .remove("catalog");
    config["provider"]["id"] = "vllm".into();
    config["provider"]["model"] = "qwen3.8-27b".into();
    config["provider"]["base_model"] = "qwen3.8-27b".into();
    config["provider"]["family"] = "qwen3".into();
    config["provider"]["protocol_family"] = "openai-compatible".into();
    config["provider"]["endpoint"] = "https://local.example/v1".into();
    fs::write(path, serde_json::to_vec(&config)?)?;
    fs::remove_file(root.join("model-catalog.json"))?;
    let listing = serde_json::json!({"data":[
        {"id":"qwen3.8-27b","max_model_len":context}, {"id":"unannounced-model"}
    ]});
    fs::write(
        root.join("account-models.json"),
        serde_json::to_vec(&listing)?,
    )?;
    Ok(())
}

#[test]
fn sc_fr01_local_context_reaches_inference_without_a_public_catalog(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("sc-fr01-local-context");
    prepare(&root, 120_000);
    configure(&root, Some(200_000))?;
    let provider = ProviderFixture::start(vec![Script::CompatibleSuccess]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let (status, bytes) = request(address, "GET", "/api/model", "");
    assert_eq!(status, 200);
    let _: grapt_api::u3a::ModelListResponseDto =
        grapt_api::u3a::decode_page(&bytes, grapt_api::u3a::U3aLimits::production()?)?;
    let models: serde_json::Value = serde_json::from_slice(&bytes)?;
    assert_eq!(models["data"].as_array().ok_or("model list")?.len(), 2);
    assert_eq!(models["data"][0]["limit"]["context"], 200000);
    assert_eq!(models["data"][1]["limit"]["context"], 0);
    assert!(models["data"][1]["settings"]["metadata"]["unknown"]
        .as_array()
        .ok_or("unknown metadata")?
        .contains(&serde_json::json!("context")));
    let session = create(address);
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"id":"msg_sc_fr01_local","text":"reply briefly","delivery":"queue","resume":true}"#,
    );
    permission_residuals::wait_session_idle(address, &session);
    child.stop_after_witness(&root);
    drop(child);
    let bodies = locked(&provider.bodies);
    assert_eq!(bodies.len(), 1, "the local model must reach inference");
    let body: serde_json::Value = serde_json::from_str(&bodies[0])?;
    assert_eq!(body["model"], "qwen3.8-27b");
    drop(bodies);
    process_fixture::cleanup(&root);
    Ok(())
}

#[test]
fn sc_fr01_missing_context_fails_startup_before_any_provider_request(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    for missing_listing in [false, true] {
        let root = root(if missing_listing {
            "sc-fr01-missing-listing"
        } else {
            "sc-fr01-missing-context"
        });
        prepare(&root, 120_000);
        configure(&root, None)?;
        if missing_listing {
            fs::remove_file(root.join("account-models.json"))?;
        }
        let provider = ProviderFixture::start(vec![Script::CompatibleSuccess]);
        let mut child = spawn(&root, provider.address);
        let mut exited = false;
        let wait = PollDeadline::within(Duration::from_secs(30));
        while wait.pending() {
            if child.try_wait()?.is_some() {
                exited = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            exited,
            "missing metadata did not refuse startup within 30 seconds"
        );
        let output = child.wait_with_output()?;
        assert!(!output.status.success());
        let diagnostic = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if missing_listing {
            assert!(diagnostic.contains("account-models.json"), "{diagnostic}");
        } else {
            // A local server preset names the login that reads the window.
            assert!(diagnostic.contains("context window"), "{diagnostic}");
            assert!(diagnostic.contains("vllm/qwen3.8-27b"), "{diagnostic}");
            assert!(diagnostic.contains("grapt login vllm"), "{diagnostic}");
        }
        assert!(!root.join("serve-ready.json").exists());
        assert!(locked(&provider.bodies).is_empty());
        process_fixture::cleanup(&root);
    }
    Ok(())
}

/// A first request is judged by what the provider could charge, not one token
/// per byte: 32K and 40K local models run it, and a 4K one is refused unsent.
#[test]
fn sc_fr01_a_small_local_window_runs_a_first_turn_that_fits(
) -> Result<(), Box<dyn std::error::Error>> {
    for (context, sent) in [(32_768u64, 1), (40_960, 1), (4_096, 0)] {
        let _journey = process_journey_custody();
        let root = root(&format!("sc-fr01-window-{context}"));
        prepare(&root, 120_000);
        configure(&root, Some(context))?;
        let provider = ProviderFixture::start(vec![Script::CompatibleSuccess]);
        let mut child = spawn(&root, provider.address);
        let address = await_ready(&root, &mut child);
        let session = create(address);
        json(
            address,
            "POST",
            &format!("/api/session/{session}/prompt"),
            r#"{"id":"msg_sc_fr01_window","text":"reply briefly","delivery":"queue","resume":true}"#,
        );
        permission_residuals::wait_session_idle(address, &session);
        child.stop_after_witness(&root);
        drop(child);
        assert_eq!(
            locked(&provider.bodies).len(),
            sent,
            "{context}-token window"
        );
        process_fixture::cleanup(&root);
    }
    Ok(())
}

#[test]
fn a_local_reasoning_stream_keeps_the_cli_alive() -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("local-reasoning-stream");
    prepare(&root, 120_000);
    configure(&root, Some(128_000))?;
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let mut child = spawn(&root, listener.local_addr()?);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    let service = root.to_str().ok_or("service path")?;
    let mut cli = Command::new(cli_continuity::cli_binary());
    cli.current_dir(&root).args([
        "run",
        "--service",
        service,
        "--session",
        &session,
        "--prompt",
        "reason briefly",
    ]);
    let sender = thread::spawn(move || -> Result<(), String> {
        let (mut socket, _) = PollDeadline::within(Duration::from_secs(30))
            .poll(Duration::from_millis(10), || match listener.accept() {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => None,
                result => Some(result),
            })
            .ok_or("local provider request did not arrive")?
            .map_err(|error| error.to_string())?;
        socket
            .set_nonblocking(false)
            .map_err(|error| error.to_string())?;
        provider_fixture::read_provider_request(&mut socket).map_err(|error| error.to_string())?;
        socket
            .set_write_timeout(Some(Duration::from_secs(5)))
            .map_err(|error| error.to_string())?;
        send_reasoning(&mut socket).map_err(|error| error.to_string())
    });
    let (code, stdout, stderr) = project_list::bounded(cli, Duration::from_secs(390));
    child.stop_after_witness(&root);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("reasoning stream complete"), "{stdout}");
    sender.join().map_err(|_| "provider fixture panicked")??;
    drop(child);
    process_fixture::cleanup(&root);
    Ok(())
}

fn send_reasoning(socket: &mut TcpStream) -> std::io::Result<()> {
    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")?;
    let mut send = |event: &str| -> std::io::Result<()> {
        write!(socket, "{:x}\r\n{event}\r\n", event.len())?;
        socket.flush()
    };
    // 325 seconds of reasoning before the first text or completed message.
    for _ in 0..65 {
        send(concat!(
            r#"data: {"choices":[{"index":0,"delta":{"reasoning_content":"thinking "},"finish_reason":null}]}"#,
            "\n\n"
        ))?;
        thread::sleep(Duration::from_secs(5));
    }
    send(concat!(
        r#"data: {"choices":[{"index":0,"delta":{"content":"reasoning stream complete"},"finish_reason":null}]}"#,
        "\n\n",
        r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
        "\n\n",
        r#"data: {"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":5,"total_tokens":25}}"#,
        "\n\n",
        "data: [DONE]\n\n"
    ))?;
    socket.write_all(b"0\r\n\r\n")
}

#[test]
fn a_discovered_local_effort_reaches_the_request() -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("local-reasoning-effort");
    prepare(&root, 120_000);
    configure(&root, Some(128_000))?;
    let provider = ProviderFixture::start(vec![
        Script::CompatibleSuccess,
        Script::Refused {
            status: 400,
            body: r#"{"error":{"message":"the endpoint rejected max effort"}}"#,
        },
    ]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    let service = root.to_str().ok_or("service path")?;
    let run = |effort| {
        cli_continuity::cli(
            &root,
            &[
                "run",
                "--service",
                service,
                "--session",
                &session,
                "--reasoning-effort",
                effort,
                "--prompt",
                "reply briefly",
            ],
        )
    };
    let invalid = run("made-up");
    assert_eq!(invalid.code, Some(4), "{}", invalid.stderr);
    assert!(
        invalid.stderr.contains("unknown reasoning effort"),
        "{}",
        invalid.stderr
    );
    assert!(locked(&provider.bodies).is_empty());
    let valid = run("high");
    assert_eq!(valid.code, Some(0), "{}", valid.stderr);
    let refused = run("max");
    assert_eq!(refused.code, Some(12), "{}", refused.stderr);
    assert!(
        refused.stderr.contains("the endpoint rejected max effort"),
        "{}",
        refused.stderr
    );
    let bodies = locked(&provider.bodies);
    assert_eq!(bodies.len(), 2);
    for (body, expected) in bodies.iter().zip(["high", "max"]) {
        let body: serde_json::Value = serde_json::from_str(body)?;
        assert_eq!(body["reasoning_effort"], expected);
    }
    drop(bodies);
    child.stop_after_witness(&root);
    drop(child);
    process_fixture::cleanup(&root);
    Ok(())
}
