use super::*;
use std::sync::mpsc;
type TestResult = Result<(), Box<dyn std::error::Error>>;

fn controller() -> (Connect, mpsc::Receiver<Request>, mpsc::SyncSender<Reply>) {
    let (requests, incoming) = mpsc::sync_channel(2);
    let (outgoing, replies) = mpsc::sync_channel(4);
    (
        Connect {
            worker: Some(Worker { requests, replies }),
            first: true,
            ..Default::default()
        },
        incoming,
        outgoing,
    )
}
fn providers() -> Result<Vec<IntegrationInfoDto>, serde_json::Error> {
    serde_json::from_value(serde_json::json!([
        {"id":"openai","name":"OpenAI","methods":[{"type":"oauth","id":"chatgpt-browser","label":"ChatGPT browser"},{"type":"oauth","id":"chatgpt-device","label":"ChatGPT device"},{"type":"key"}],"connections":[]},
        {"id":"anthropic","name":"Anthropic","methods":[{"type":"key"},{"type":"oauth","id":"forbidden-subscription","label":"Subscription"}],"connections":[]}
    ]))
}
fn press(connect: &mut Connect, key: KeyCode) {
    connect.key(KeyEvent::new(key, KeyModifiers::NONE));
}

#[test]
fn fresh_profile_accepts_keys_in_the_dialog_and_existing_connections_skip_it() -> TestResult {
    let (connect, incoming, outgoing) = controller();
    let mut ui = crate::ui::Ui::new(false);
    ui.connect = connect;
    ui.input.composer.insert_str("keep my draft");
    outgoing.send(Reply::Catalog(providers()?, false))?;
    assert_eq!(ui.connect.poll(), (true, false));
    assert!(
        !ui.connect.visible(),
        "fresh profile must not force-open connect modal"
    );
    ui.connect.open(None);
    let _ = incoming.try_recv();
    outgoing.send(Reply::Catalog(providers()?, false))?;
    assert_eq!(ui.connect.poll(), (true, false));
    assert!(ui.connect.visible());
    ui.connect.paste("Anthropic");
    press(&mut ui.connect, KeyCode::Enter);
    assert!(ui
        .connect
        .pane
        .as_ref()
        .ok_or("pane")?
        .choices()
        .iter()
        .all(|c| !matches!(c, Choice::OAuth(_))));
    crate::keys::paste("test-private-key\n", &mut ui);
    assert_eq!(crate::keys::draft(&ui), "keep my draft");
    press(&mut ui.connect, KeyCode::Down);
    ui.connect.paste("Work");
    press(&mut ui.connect, KeyCode::Enter);
    let Request::Key(id, body) = incoming.try_recv()? else {
        return Err("expected key connect".into());
    };
    assert_eq!(id.as_str(), "anthropic");
    assert_eq!(body.key.as_str(), "test-private-key");
    assert_eq!(body.label.as_present().map(|s| s.as_str()), Some("Work"));
    assert!(!format!("{body:?}").contains("test-private-key"));
    assert_eq!(crate::keys::draft(&ui), "keep my draft");
    outgoing.send(Reply::Catalog(providers()?, true))?;
    assert_eq!(ui.connect.poll(), (true, true));
    let (mut connected, existing_requests, reply) = controller();
    let mut rows = providers()?;
    let mut row = serde_json::to_value(&rows[0])?;
    row["connections"] =
        serde_json::json!([{"type":"credential","id":"cred_existing","label":"Saved"}]);
    rows[0] = serde_json::from_value(row)?;
    reply.send(Reply::Catalog(rows, false))?;
    connected.poll();
    assert!(!connected.visible());
    ui.connect = connected;
    ui.workspace.edit().directory = Some("/work/current".into());
    let (backend, _requests, _wakeups) = crate::test_support::backend();
    crate::handle_key(
        KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
        &mut ui,
        &backend,
    )?;
    assert!(ui.connect.visible());
    assert!(
        matches!(existing_requests.try_recv()?, Request::List(Some(directory)) if directory == "/work/current")
    );
    assert_eq!(crate::keys::draft(&ui), "keep my draft");
    Ok(())
}

#[test]
fn escape_cancels_a_late_oauth_start_and_failed_cancellation_remains_visible() -> TestResult {
    let (mut connect, incoming, outgoing) = controller();
    connect.open(None);
    let _ = incoming.try_recv();
    outgoing.send(Reply::Catalog(providers()?, false))?;
    connect.poll();
    press(&mut connect, KeyCode::Enter);
    press(&mut connect, KeyCode::Enter);
    assert!(matches!(incoming.try_recv()?, Request::OAuth(_, _)));
    press(&mut connect, KeyCode::Esc);
    outgoing.send(Reply::Attempt(serde_json::from_value(serde_json::json!({
        "attemptID":"attempt-one","url":"https://example.test/sign-in","instructions":"Sign in", "mode":"auto","time":{"created":1,"expires":100}
    }))?))?;
    connect.poll();
    assert!(matches!(incoming.try_recv()?, Request::Cancel));
    outgoing.send(Reply::Failed(super::ConnectError::Unconfirmed(
        grapt_client::TransportError::NotConnected,
    )))?;
    connect.poll();
    assert!(connect.visible());
    // Failure cannot trap terminal input; reopening retains the attempt.
    press(&mut connect, KeyCode::Esc);
    assert!(!connect.visible());
    assert!(connect
        .notice
        .as_ref()
        .is_some_and(|s| s.contains("not confirmed")));
    connect.open(None);
    assert!(connect.visible());
    press(&mut connect, KeyCode::Esc);
    assert!(matches!(incoming.try_recv()?, Request::Cancel));
    outgoing.send(Reply::Cancelled)?;
    assert_eq!(connect.poll(), (true, true));
    assert!(!connect.visible());
    Ok(())
}

#[test]
fn aws_chain_retry_retains_the_explicit_profile_after_refusal() -> TestResult {
    let (mut connect, incoming, outgoing) = controller();
    let providers = serde_json::from_value(serde_json::json!([
        {"id":"amazon-bedrock", "name":"Bedrock", "methods":[{"type":"key"}], "connections":[]}
    ]))?;
    connect.open(None);
    let _ = incoming.try_recv();
    outgoing.send(Reply::Catalog(providers, false))?;
    connect.poll();
    press(&mut connect, KeyCode::Enter);
    press(&mut connect, KeyCode::Enter);
    connect.paste("work");
    for _ in 0..3 {
        press(&mut connect, KeyCode::Down);
    }
    connect.paste("fixture-model");
    press(&mut connect, KeyCode::Down);
    connect.paste("us-east-1");
    for attempt in 0..2 {
        press(&mut connect, KeyCode::Enter);
        let Request::Key(id, body) = incoming.try_recv()? else {
            return Err("expected AWS key-connect request".into());
        };
        assert_eq!(id.as_str(), "amazon-bedrock");
        assert!(body.key.as_str().is_empty());
        let native = body
            .bedrock
            .as_present()
            .ok_or("Bedrock coordinates absent")?;
        let Some(grapt_api::wire::BedrockAuthRequestDto::AwsChain { profile }) =
            native.auth.as_present()
        else {
            return Err("AWS selection absent".into());
        };
        assert_eq!(
            profile.as_present().map(|s| s.as_str()),
            Some("work"),
            "attempt {attempt} changed the credential source"
        );
        if attempt == 0 {
            outgoing.send(Reply::Failed(super::ConnectError::Credentials(
                grapt_api::wire::INTEGRATION_AWS_CREDENTIALS_MESSAGE,
            )))?;
            connect.poll();
        }
    }
    Ok(())
}

#[test]
fn ctrl_c_on_a_busy_screen_cancels_then_quits() -> TestResult {
    let (mut ui, (connect, _incoming, _outgoing)) = (crate::ui::Ui::new(false), controller());
    let (backend, _received, _) = crate::test_support::backend();
    ui.connect = connect;
    ui.connect.open(None);
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    let mut press = |at| crate::ui_ops::quit::key(ctrl_c, &mut ui, &backend, at);
    assert_eq!(
        press(std::time::Duration::ZERO),
        Some(false),
        "the first cancels and arms"
    );
    assert_eq!(
        press(std::time::Duration::from_millis(50)),
        Some(true),
        "the second leaves"
    );
    Ok(())
}

#[test]
fn providers_screen_renders_prominent_search_bar_and_resets_on_backspace_and_ctrl_u() -> TestResult
{
    use ratatui::{backend::TestBackend, layout::Rect, Terminal};

    let (mut connect, incoming, outgoing) = controller();
    connect.open(None);
    let _ = incoming.try_recv();
    outgoing.send(Reply::Catalog(providers()?, false))?;
    assert_eq!(connect.poll(), (true, false));

    let palette = crate::transcript::palette::Palette::new(false);
    let draw_text = |connect: &mut Connect| -> Result<(String, ratatui::buffer::Buffer), Box<dyn std::error::Error>> {
        let mut terminal = Terminal::new(TestBackend::new(80, 18))?;
        terminal.draw(|frame| connect.draw(frame, Rect::new(0, 0, 80, 18), palette))?;
        let buffer = terminal.backend().buffer().clone();
        let mut text = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        Ok((text, buffer))
    };

    let (initial, buffer) = draw_text(&mut connect)?;
    assert!(
        initial.contains("Search (2)"),
        "missing search count:\n{initial}"
    );
    assert!(
        initial.contains("Type to filter providers"),
        "missing search placeholder:\n{initial}"
    );
    assert!(
        initial.contains("Type to search"),
        "missing search footer hint:\n{initial}"
    );
    // Provider rows inside the modal sit cleanly on `palette.panel` rather than
    // painting darker `palette.background` strips behind text.
    let mut found_row = false;
    for y in 4..buffer.area.height {
        let line: String = (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect();
        if let Some(col) = line.find("OpenAI") {
            let cell = &buffer[(u16::try_from(col)?, y)];
            assert_eq!(
                cell.bg,
                palette.selection(),
                "selected option must use full-width selection background"
            );
            found_row = true;
        }
        if let Some(col) = line.find("Anthropic") {
            let cell = &buffer[(u16::try_from(col)?, y)];
            assert_eq!(
                cell.bg, palette.panel,
                "unselected option must use panel background"
            );
        }
    }
    assert!(found_row, "OpenAI row not rendered:\n{initial}");

    // Filtering narrows results, updates match count, and offers Ctrl+U clear.
    connect.paste("open");
    let (filtered, _) = draw_text(&mut connect)?;
    assert!(
        filtered.contains("Search (1 of 2)"),
        "missing filtered count:\n{filtered}"
    );
    assert!(
        filtered.contains("Ctrl+U clear"),
        "missing Ctrl+U hint:\n{filtered}"
    );
    assert!(filtered.contains("OpenAI") && !filtered.contains("Anthropic"));

    // No-match state gives a clear recovery hint.
    connect.paste("zzz");
    let (empty, _) = draw_text(&mut connect)?;
    assert!(
        empty.contains("No providers match \"openzzz\""),
        "missing empty-filter hint:\n{empty}"
    );

    // Ctrl+U clears the filter and restores all providers.
    connect.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    let (cleared, _) = draw_text(&mut connect)?;
    assert!(
        cleared.contains("Search (2)"),
        "Ctrl+U did not restore all providers:\n{cleared}"
    );
    assert!(cleared.contains("OpenAI") && cleared.contains("Anthropic"));

    // A long query trims from the left so the tail being typed and cursor stay visible.
    let long = format!("{}tail-end", "x".repeat(90));
    connect.paste(&long);
    let (long_view, _) = draw_text(&mut connect)?;
    assert!(
        long_view.contains("tail-end█"),
        "long search query dropped its typed tail or cursor:
{long_view}"
    );
    connect.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));

    // Moving down then pressing Backspace resets selection to the top.
    connect.paste("a");
    press(&mut connect, KeyCode::Down);
    assert_eq!(connect.pane.as_ref().ok_or("pane")?.selected, 1);
    press(&mut connect, KeyCode::Backspace);
    assert_eq!(connect.pane.as_ref().ok_or("pane")?.selected, 0);
    Ok(())
}

#[test]
fn hero_shows_connect_hint_only_after_catalog_confirms_zero_connections() -> TestResult {
    use ratatui::{backend::TestBackend, Terminal};

    let (connect, _incoming, outgoing) = controller();
    let mut ui = crate::ui::Ui::new(false);
    ui.connect = connect;
    ui.status = "Connected; choose agent and model".into();
    assert!(!ui.connect.zero_connections());

    outgoing.send(Reply::Catalog(providers()?, false))?;
    assert_eq!(ui.connect.poll(), (true, false));
    assert!(ui.connect.zero_connections());

    let mut terminal = Terminal::new(TestBackend::new(80, 24))?;
    terminal.draw(|frame| ui.draw(frame))?;
    let screen: String = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(
        screen.contains("No provider") && screen.contains("/connect"),
        "confirmed zero connections must show /connect hint:\n{screen}"
    );
    Ok(())
}

#[test]
fn a_click_on_the_sign_in_link_opens_the_whole_link() -> TestResult {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let (mut connect, incoming, outgoing) = controller();
    connect.open(None);
    let _ = incoming.try_recv();
    outgoing.send(Reply::Catalog(providers()?, false))?;
    connect.poll();
    press(&mut connect, KeyCode::Enter);
    press(&mut connect, KeyCode::Enter);
    assert!(matches!(incoming.try_recv()?, Request::OAuth(_, _)));
    // Longer than the panel is wide, below instructions that wrap.
    let url = format!("https://example.test/sign-in?state={}", "s".repeat(160));
    outgoing.send(Reply::Attempt(serde_json::from_value(serde_json::json!({
        "attemptID":"attempt-one","url":url,"mode":"auto","time":{"created":1,"expires":100},
        "instructions":"Sign in with the account that holds your subscription, then return here to finish connecting."
    }))?))?;
    connect.poll();
    let mut ui = crate::ui::Ui::new(false);
    ui.connect = connect;
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24))?;
    terminal.draw(|frame| ui.draw(frame))?;
    let buffer = terminal.backend().buffer();
    let row = |y: u16| (0..80).map(|x| buffer[(x, y)].symbol()).collect::<String>();
    let link = (0..24)
        .find(|&y| row(y).contains("https://example.test/sign-in"))
        .ok_or("link not painted")?;
    let column = row(link).find("https").ok_or("no link")? as u16 + 10;
    let mut click = |row: u16, modifiers: KeyModifiers| {
        let event = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers,
        };
        crate::mouse::handle(event, &mut ui)
    };
    click(link - 1, KeyModifiers::NONE);
    assert!(incoming.try_recv().is_err(), "only the link opens");
    for modifiers in [KeyModifiers::NONE, KeyModifiers::CONTROL] {
        assert!(click(link, modifiers));
        match incoming.try_recv()? {
            Request::Open(opened) => assert_eq!(opened, url),
            _ => return Err("the click did not open the browser".into()),
        }
    }
    // A permission modal covers the connect panel: clicking behind it must not launch the browser.
    ui.permission_update(Some(grapt_client::PermissionAsk {
        session_id: grapt_client::wire::session_id("ses_oauth_modal")?,
        request_id: grapt_client::wire::permission_id("per_oauth_modal")?,
        title: "shell".into(),
        subtitle: "review".into(),
        live: true,
        allow_always: true,
        call: None,
        preview: None,
    }));
    crate::mouse::handle(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row: link,
            modifiers: KeyModifiers::NONE,
        },
        &mut ui,
    );
    assert!(
        incoming.try_recv().is_err(),
        "OAuth link opened behind a permission modal"
    );
    Ok(())
}

#[test]
fn submitting_a_prompt_with_zero_connections_keeps_draft_and_guides_to_connect() -> TestResult {
    let (connect, _incoming, outgoing) = controller();
    let mut ui = crate::ui::Ui::new(false);
    ui.connect = connect;
    ui.status = "Connected; choose agent and model".into();
    outgoing.send(Reply::Catalog(providers()?, false))?;
    assert_eq!(ui.connect.poll(), (true, false));
    assert!(ui.connect.zero_connections());

    let (backend, requests, _wakeups) = crate::test_support::backend();
    // Bare Enter on an empty draft with zero images stays quiet.
    crate::handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut ui,
        &backend,
    )?;
    assert_eq!(ui.status, "Connected; choose agent and model");
    assert!(requests.try_recv().is_err());

    // Non-empty prompt with zero connections keeps the draft and guides to /connect.
    ui.input.composer.insert_str("hello world");
    crate::handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut ui,
        &backend,
    )?;
    assert_eq!(crate::keys::draft(&ui), "hello world");
    assert!(
        requests.try_recv().is_err(),
        "prompt must not be sent when zero providers are connected"
    );
    assert!(
        ui.status.contains("/connect") && ui.status.contains("Ctrl+A"),
        "unexpected status: {}",
        ui.status
    );

    // Once an external provider connect populates ui.session.model, stale
    // zero_connections() must not block submission.
    let model = grapt_client::wire::ModelRow {
        id: grapt_client::wire::model_id("gpt-6")?,
        provider_id: grapt_client::wire::provider_id("openai")?,
        name: "GPT-6".into(),
        variant: None,
        default_effort: None,
        enabled: true,
        context_window: None,
        capabilities: grapt_client::wire::ModelCapabilities::default(),
    };
    ui.session.set(|part| &mut part.model, Some(model));
    crate::handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut ui,
        &backend,
    )?;
    assert!(
        requests.try_recv().is_ok(),
        "live model from external connect must allow prompt submission"
    );
    Ok(())
}

#[test]
fn local_vllm_connect_uses_arrow_keys_and_marks_api_key_optional() -> TestResult {
    use ratatui::{backend::TestBackend, layout::Rect, Terminal};

    let (mut connect, incoming, outgoing) = controller();
    let vllm: Vec<IntegrationInfoDto> = serde_json::from_value(serde_json::json!([
        {"id":"vllm","name":"vLLM","methods":[{"type":"key"}],"connections":[]}
    ]))?;
    connect.open(None);
    let _ = incoming.try_recv();
    outgoing.send(Reply::Catalog(vllm, false))?;
    connect.poll();
    press(&mut connect, KeyCode::Enter);

    let palette = crate::transcript::palette::Palette::new(false);
    let mut terminal = Terminal::new(TestBackend::new(90, 22))?;
    terminal.draw(|frame| connect.draw(frame, Rect::new(0, 0, 90, 22), palette))?;
    let rendered: String = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(
        rendered.contains("API key (optional)"),
        "vLLM form must mark API key optional:\n{rendered}"
    );
    assert!(
        rendered.contains("API key optional for local HTTP"),
        "vLLM header must explain optional local HTTP key:\n{rendered}"
    );
    assert!(
        rendered.contains("http://127.0.0.1:8000/v1"),
        "vLLM URL field must display default loopback address:\n{rendered}"
    );
    assert!(
        rendered.contains("↑↓ switch field"),
        "form footer must advertise arrow navigation:\n{rendered}"
    );
    assert!(
        !rendered.contains("Tab"),
        "form must not advertise Tab navigation:\n{rendered}"
    );

    // Tab must not navigate fields; Up/Down directional keys switch fields.
    press(&mut connect, KeyCode::Tab);
    assert_eq!(connect.pane.as_ref().ok_or("pane")?.key_field, 0);
    press(&mut connect, KeyCode::Down);
    assert_eq!(connect.pane.as_ref().ok_or("pane")?.key_field, 1);
    connect.paste("Glimmer 1.5");
    press(&mut connect, KeyCode::Down);
    assert_eq!(connect.pane.as_ref().ok_or("pane")?.key_field, 2);
    connect.paste("http://127.0.0.1:8001/v1");
    press(&mut connect, KeyCode::Up);
    assert_eq!(connect.pane.as_ref().ok_or("pane")?.key_field, 1);
    press(&mut connect, KeyCode::Enter);

    let Request::Key(id, body) = incoming.try_recv()? else {
        return Err("expected vLLM key-connect request".into());
    };
    assert_eq!(id.as_str(), "vllm");
    assert!(body.key.as_str().is_empty());
    assert_eq!(
        body.label.as_present().map(|s| s.as_str()),
        Some("Glimmer 1.5")
    );
    let custom = body.custom.as_present().ok_or("custom endpoint missing")?;
    assert_eq!(custom.endpoint.as_str(), "http://127.0.0.1:8001/v1");
    Ok(())
}

#[test]
fn cloudflare_gateway_connect_navigates_with_arrow_keys_only() -> TestResult {
    use ratatui::{backend::TestBackend, layout::Rect, Terminal};

    let (mut connect, incoming, outgoing) = controller();
    let cf: Vec<IntegrationInfoDto> = serde_json::from_value(serde_json::json!([
        {"id":"cloudflare-ai-gateway","name":"Cloudflare AI Gateway","methods":[{"type":"key"}],"connections":[]}
    ]))?;
    connect.open(None);
    let _ = incoming.try_recv();
    outgoing.send(Reply::Catalog(cf, false))?;
    connect.poll();
    press(&mut connect, KeyCode::Enter);

    let palette = crate::transcript::palette::Palette::new(false);
    let mut terminal = Terminal::new(TestBackend::new(90, 22))?;
    terminal.draw(|frame| connect.draw(frame, Rect::new(0, 0, 90, 22), palette))?;
    let rendered: String = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(
        rendered.contains("↑↓ switch field"),
        "missing footer:\n{rendered}"
    );
    assert!(
        !rendered.contains("Tab"),
        "unexpected Tab hint:\n{rendered}"
    );

    // Tab does nothing; Down/Up move across Token -> Label -> Account -> Gateway -> Provider.
    connect.paste("cf-tok");
    press(&mut connect, KeyCode::Tab);
    connect.paste("-2");
    press(&mut connect, KeyCode::Down);
    connect.paste("work");
    press(&mut connect, KeyCode::Down);
    connect.paste("acct-1");
    press(&mut connect, KeyCode::Down);
    connect.paste("gw-1");
    press(&mut connect, KeyCode::Down);
    connect.paste("openai");
    press(&mut connect, KeyCode::Up);
    press(&mut connect, KeyCode::Enter);

    let Request::Key(id, body) = incoming.try_recv()? else {
        return Err("expected Cloudflare gateway connect request".into());
    };
    assert_eq!(id.as_str(), "cloudflare-ai-gateway");
    assert_eq!(body.key.as_str(), "cf-tok-2");
    let gw = body
        .cloudflare
        .as_present()
        .ok_or("gateway payload missing")?;
    assert_eq!(gw.account.as_str(), "acct-1");
    assert_eq!(gw.gateway.as_str(), "gw-1");
    assert_eq!(gw.provider.as_str(), "openai");
    Ok(())
}

#[test]
fn compact_terminal_scrolls_focused_vllm_field_and_keeps_footer_visible() -> TestResult {
    use ratatui::{backend::TestBackend, Terminal};
    let (mut connect, _incoming, outgoing) = controller();
    let vllm_providers: Vec<IntegrationInfoDto> = serde_json::from_value(serde_json::json!([
        {"id":"vllm","name":"vLLM","methods":[{"type":"key"}],"connections":[]}
    ]))?;
    connect.open(None);
    outgoing.send(Reply::Catalog(vllm_providers, false))?;
    connect.poll();
    press(&mut connect, KeyCode::Enter);
    press(&mut connect, KeyCode::Up);
    connect.paste("12345");
    let mut terminal = Terminal::new(TestBackend::new(45, 10))?;
    terminal.draw(|frame| {
        let area = frame.area();
        connect.draw(frame, area, crate::transcript::palette::Palette::new(false));
    })?;
    let rendered: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(
        rendered.contains("Context window (tokens): 12345"),
        "focused field value must stay scrolled into view at 45x10, got:\n{rendered}"
    );
    assert!(
        rendered.contains("Enter save"),
        "navigation footer must remain visible at 45x10, got:\n{rendered}"
    );
    // Tiny terminal heights (0, 1, 2) render cleanly without panic or underflow.
    for h in [0u16, 1, 2] {
        let mut tiny = Terminal::new(TestBackend::new(20, h))?;
        tiny.draw(|frame| {
            let area = frame.area();
            connect.draw(frame, area, crate::transcript::palette::Palette::new(false));
        })?;
    }
    assert_eq!(
        super::draw::wrap_text("abc def", 3),
        vec!["abc".to_owned(), "def".to_owned()]
    );
    Ok(())
}
