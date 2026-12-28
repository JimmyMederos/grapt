//! SC-CACHE-04: shared prefix bytes and System authority on real Product requests.
use super::*;

#[test]
fn cache04_two_native_sessions_share_the_cached_system_prefix_and_hour_ttl(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("cache04-session-prefix");
    prepare(&root, 120_000);
    context_quality::configure_anthropic(&root, 200_000);
    let provider = ProviderFixture::start(vec![
        context_quality::anthropic_text("first done", serde_json::json!({"input_tokens":20})),
        context_quality::anthropic_text("second done", serde_json::json!({"input_tokens":20})),
    ]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let mut sessions = Vec::new();
    for _ in 0..2 {
        let session = create(address);
        context_quality::select_anthropic(address, &session);
        json(
            address,
            "POST",
            &format!("/api/session/{session}/prompt"),
            r#"{"text":"hello"}"#,
        );
        permission_residuals::wait_session_idle(address, &session);
        sessions.push(session);
    }
    assert_ne!(sessions[0], sessions[1]);
    let bodies = locked(&provider.bodies)
        .iter()
        .map(|raw| serde_json::from_str::<serde_json::Value>(raw))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["tools"], bodies[1]["tools"]);
    assert_eq!(bodies[0]["system"][0], bodies[1]["system"][0]);
    for (body, session) in bodies.iter().zip(sessions) {
        assert_eq!(body["max_tokens"], 32000);
        let system = body["system"].as_array().ok_or("System blocks")?;
        assert_eq!(system.len(), 2);
        assert_eq!(
            system[0]["cache_control"],
            serde_json::json!({"type":"ephemeral","ttl":"1h"})
        );
        assert!(!system[0].to_string().contains(&session));
        assert!(system[1]["text"]
            .as_str()
            .ok_or("session context")?
            .contains(&session));
        assert!(system[1].get("cache_control").is_none());
        assert!(!body["messages"].to_string().contains(&session));
        assert_eq!(
            body["tools"]
                .as_array()
                .and_then(|tools| tools.last())
                .ok_or("last tool")?["cache_control"]["ttl"],
            "1h"
        );
    }
    child.stop_after_witness(&root);
    drop(child);
    process_fixture::cleanup(&root);
    Ok(())
}

/// The markers of a request's stable prefix (last tool, first system block)
/// and of its rolling conversation breakpoints.
fn cache_markers(
    body: &serde_json::Value,
) -> Result<(Vec<serde_json::Value>, Vec<serde_json::Value>), Box<dyn std::error::Error>> {
    let marked = |blocks: &serde_json::Value| -> Vec<serde_json::Value> {
        let blocks = blocks.as_array().into_iter().flatten();
        blocks
            .filter_map(|block| block.get("cache_control").cloned())
            .collect()
    };
    let mut stable = marked(&body["tools"]);
    stable.extend(marked(&body["system"]));
    let messages = body["messages"].as_array().ok_or("messages")?;
    let rolling = messages.iter().flat_map(|m| marked(&m["content"]));
    Ok((stable, rolling.collect()))
}

/// One service, driven by API clients and by the shipped `grapt run`.
struct TtlJourney {
    layout: process_fixture::SiblingWorkspace,
    provider: ProviderFixture,
    turns: usize,
}

impl TtlJourney {
    fn prepare(label: &str, answers: usize) -> (PathBuf, Self) {
        let base = root(label);
        let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
        context_quality::configure_anthropic(&layout.service, 200_000);
        let usage = serde_json::json!({"input_tokens":20});
        let answer = || context_quality::anthropic_text("done", usage.clone());
        let provider = ProviderFixture::start((0..answers).map(|_| answer()).collect());
        let journey = Self {
            layout,
            provider,
            turns: 0,
        };
        (base, journey)
    }

    /// Set `prompt_cache_ttl` in the user's profile or in the repository.
    fn configure(&self, repository: bool, ttl: &str) -> Result<(), Box<dyn std::error::Error>> {
        if repository {
            let config = serde_json::json!({ "prompt_cache_ttl": ttl });
            fs::write(self.layout.workspace.join("grapt.json"), config.to_string())?;
            return Ok(());
        }
        let path = self.layout.service.join("grapt.jsonc");
        let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
        config["prompt_cache_ttl"] = ttl.into();
        fs::write(path, config.to_string())?;
        Ok(())
    }

    /// The turn just run reached the provider with a one-hour stable prefix
    /// and `conversation` on every rolling breakpoint.
    fn expect(&mut self, turn: &str, conversation: &str) -> Result<(), Box<dyn std::error::Error>> {
        self.turns += 1;
        let bodies = locked(&self.provider.bodies);
        assert_eq!(bodies.len(), self.turns, "{turn}: provider calls");
        let (stable, rolling) =
            cache_markers(&serde_json::from_str(bodies.last().ok_or("no request")?)?)?;
        let hour = serde_json::json!({"type":"ephemeral","ttl":"1h"});
        assert_eq!(
            stable,
            [hour.clone(), hour.clone()],
            "{turn}: stable prefix"
        );
        let expected = match conversation {
            "1h" => hour,
            _ => serde_json::json!({"type":"ephemeral"}),
        };
        assert!(!rolling.is_empty(), "{turn}: no conversation breakpoint");
        assert!(
            rolling.iter().all(|marker| *marker == expected),
            "{turn}: {rolling:?}"
        );
        Ok(())
    }

    /// Whether the last request told the model of the interactive terminal.
    fn shows_terminal(&self) -> Result<bool, Box<dyn std::error::Error>> {
        let bodies = locked(&self.provider.bodies);
        let body: serde_json::Value = serde_json::from_str(bodies.last().ok_or("no request")?)?;
        let system = body["system"].to_string();
        assert!(system.contains("You are Grapt"), "{system}");
        Ok(system.contains("Interactive terminal:"))
    }

    /// One prompt from an API client, into `session` or a new one.
    fn prompt(&self, address: SocketAddr, session: Option<&str>) -> String {
        let session = session.map_or_else(
            || {
                let created = create_in(address, &self.layout.workspace);
                context_quality::select_anthropic(address, &created);
                created
            },
            str::to_owned,
        );
        let path = format!("/api/session/{session}/prompt");
        json(address, "POST", &path, r#"{"text":"hello"}"#);
        permission_residuals::wait_session_idle(address, &session);
        session
    }

    /// One `grapt run` from the repository, into `session` or a new one.
    fn run(&self, session: Option<&str>) -> Result<String, Box<dyn std::error::Error>> {
        let service = self.layout.service.to_str().ok_or("service path")?;
        let target = match session {
            Some(session) => ["--session", session],
            None => ["--model", "anthropic/claude-live"],
        };
        let mut arguments = vec!["run", "--service", service, "--jsonl"];
        arguments.extend(target);
        arguments.extend(["--prompt", "hello"]);
        let run = cli_continuity::cli(&self.layout.workspace, &arguments);
        assert_eq!(run.code, Some(0), "grapt run failed: {}", run.stderr);
        Ok(run.receipt()["session"]
            .as_str()
            .ok_or("receipt session")?
            .to_owned())
    }
}

/// Interactive conversations are cached for an hour and headless ones for five
/// minutes, only the user's own configuration changes that, and a conversation
/// keeps the lifetime it started with.
#[test]
fn conversation_cache_lifetime_follows_the_launch_and_only_the_users_configuration(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let (base, mut journey) = TtlJourney::prepare("prompt-cache-ttl", 8);
    let mut child = journey.layout.spawn(journey.provider.address);
    let address = await_ready(&journey.layout.service, &mut child);

    // The repository asks for the opposite of each default, and is ignored.
    journey.configure(true, "5m")?;
    let interactive = journey.prompt(address, None);
    journey.expect("interactive", "1h")?;
    assert!(journey.shows_terminal()?);
    journey.configure(true, "1h")?;
    let headless = journey.run(None)?;
    journey.expect("headless", "5m")?;
    assert!(!journey.shows_terminal()?);

    // The user's choice reaches new Sessions of either kind, never one whose
    // conversation has started, whoever sends its next turn.
    journey.configure(false, "1h")?;
    journey.run(None)?;
    journey.expect("headless, user 1h", "1h")?;
    journey.run(Some(&headless))?;
    journey.expect("started headless, user 1h", "5m")?;
    let window = approval::Attachment::open(address, "*");
    journey.prompt(address, Some(&headless));
    journey.expect("started headless, window attached", "5m")?;
    // A window opened mid-conversation does not move its cached prefix.
    assert!(!journey.shows_terminal()?);
    drop(window);
    journey.configure(false, "5m")?;
    journey.prompt(address, None);
    journey.expect("interactive, user 5m", "5m")?;
    journey.prompt(address, Some(&interactive));
    journey.expect("started interactive, user 5m", "1h")?;

    // The pin is durable: a restarted service reads it, not the configuration.
    journey.configure(false, "1h")?;
    child.stop_after_witness(&journey.layout.service);
    drop(child);
    let mut child = journey.layout.spawn(journey.provider.address);
    let address = await_ready(&journey.layout.service, &mut child);
    journey.prompt(address, Some(&headless));
    journey.expect("started headless, restarted", "5m")?;

    child.stop_after_witness(&journey.layout.service);
    drop(child);
    process_fixture::cleanup(&base);
    Ok(())
}

/// An unusable lifetime in the user's own configuration answers the prompt
/// itself, naming the file to fix, and the turn runs once it is fixed. One in
/// a repository has no effect, and neither touches a conversation under way.
#[test]
fn an_invalid_cache_lifetime_is_named_before_the_turn_begins_and_only_the_users_counts(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let (base, mut journey) = TtlJourney::prepare("prompt-cache-ttl-invalid", 4);
    let mut child = journey.layout.spawn(journey.provider.address);
    let address = await_ready(&journey.layout.service, &mut child);

    journey.configure(true, "2h")?;
    let started = journey.prompt(address, None);
    journey.expect("invalid repository value", "1h")?;
    journey.configure(false, "2h")?;
    journey.prompt(address, Some(&started));
    journey.expect("started, invalid user value", "1h")?;

    let blocked = create_in(address, &journey.layout.workspace);
    context_quality::select_anthropic(address, &blocked);
    let path = format!("/api/session/{blocked}/prompt");
    let answer = json(address, "POST", &path, r#"{"text":"hello"}"#);
    let named = grapt_extensions::refusal_text(
        "prompt_cache_ttl must be \"auto\", \"5m\" or \"1h\"",
        &journey.layout.service.join("grapt.jsonc"),
    );
    assert_eq!(answer["queued"]["reason"], named, "{answer}");
    assert_eq!(locked(&journey.provider.bodies).len(), journey.turns);

    // Fixed, the next turn answers the queued prompt and then its own.
    journey.configure(false, "5m")?;
    journey.prompt(address, Some(&blocked));
    journey.turns += 1;
    journey.expect("fixed", "5m")?;

    child.stop_after_witness(&journey.layout.service);
    drop(child);
    process_fixture::cleanup(&base);
    Ok(())
}
