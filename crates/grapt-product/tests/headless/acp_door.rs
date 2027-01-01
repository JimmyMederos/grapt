//! `_grapt/api` through the compiled `grapt acp` over a real service: what an
//! ACP client is refused, and that going back is told as the history has it.
#![cfg(unix)]
use super::acp_process::{now, AcpObserved, AcpProcess, ACP_FRAMES};
use super::*;
use base64::Engine as _;
use serde_json::{json as value, Value};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const DOOR: &str = "_grapt/api";
/// The most one line of output may be.
const LINE: usize = 262_144;

struct Client {
    acp: AcpProcess,
    observed: AcpObserved,
    next: u64,
    session: String,
}

impl Client {
    fn open(acp: AcpProcess, root: &Path, capabilities: Value) -> TestResult<Self> {
        let mut client = Self {
            acp,
            observed: AcpObserved::default(),
            next: 0,
            session: String::new(),
        };
        let asked = value!({"protocolVersion": 1, "clientCapabilities": capabilities});
        client.call("initialize", asked)?;
        let created = client.call("session/new", value!({"cwd": root, "mcpServers": []}))?;
        client.session = created["sessionId"]
            .as_str()
            .ok_or("no session")?
            .to_owned();
        Ok(client)
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next += 1;
        let deadline = now() + Duration::from_secs(60);
        let longest = &mut 0;
        let answer = self.acp.request_observing(
            self.next,
            method,
            params,
            deadline,
            &mut self.observed,
            |row| *longest = (*longest).max(row.to_string().len()),
        );
        assert!(*longest < LINE, "a line of {longest} bytes");
        answer
    }

    fn door(&mut self, operation: &str, body: Value) -> Result<Value, String> {
        let params = value!({"sessionId": self.session, "operation": operation, "body": body});
        self.call(DOOR, params)
    }

    fn prompt(&mut self, content: Value) -> TestResult {
        let params = value!({"sessionId": self.session, "prompt": content});
        assert_eq!(
            self.call("session/prompt", params)?["stopReason"],
            "end_turn"
        );
        Ok(())
    }

    /// The stored text of the prompt `message`, as history lists it.
    fn listed(&mut self, message: &Value) -> TestResult<Value> {
        let listed = self.door("v2.message.list", Value::Null)?;
        assert_eq!(listed["status"], 200, "{listed}");
        let rows = listed["body"]["data"].as_array().ok_or("no rows")?;
        let row = rows.iter().find(|row| &row["id"] == message);
        Ok(row.ok_or("the prompt is not in history")?["text"].clone())
    }

    fn end(mut self) {
        self.acp.cleanup();
        assert!(self.acp.cleaned_up, "the client or its service outlived it");
    }
}

fn opted() -> Value {
    value!({"_meta": {"grapt/api": {"events": false, "forms": false}}})
}

/// A rewind's preview names the prompt exactly as history stores it, so a
/// client can match the two byte for byte: several lines as they were typed,
/// a picture's name after the text it came with, and nothing for a picture
/// on its own.
#[test]
fn a_previewed_prompt_is_the_stored_message_byte_for_byte() -> TestResult {
    let _journey = process_journey_custody();
    let root = root("acp-door-embedded");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 500_000);
    image_view::configure_responses(&root, "openai-responses", true)?;
    let pixels = root.join("pixels.png");
    image::RgbaImage::from_pixel(8, 6, image::Rgba([22, 132, 245, 255])).save(&pixels)?;
    let data = base64::engine::general_purpose::STANDARD.encode(fs::read(&pixels)?);
    let image = value!({"type": "image", "mimeType": "image/png", "data": data});
    let lines = "first line\n\n  indented\tthird \"é漢🦀\"\\n\nlast line  ";
    let long = "an answer past one line of output, \"quoted\"\n".repeat(5_700);
    let provider = ProviderFixture::start(vec![
        Script::text_unmetered(&long),
        Script::Success,
        Script::Success,
    ]);
    let acp = AcpProcess::start(&root, provider.address, ACP_FRAMES);
    let mut client = Client::open(acp, &root, opted())?;
    let text = value!({"type": "text", "text": lines});
    client.prompt(value!([text]))?;

    // Longer than one line of output: it comes in parts that join to it.
    let mut part = client.door("v2.message.list", Value::Null)?;
    let (mut joined, mut parts) = (String::new(), 1);
    while let Some(next) = part["next"].as_str().map(str::to_owned) {
        joined += part["part"].as_str().ok_or("no part")?;
        part = client.call(DOOR, value!({ "next": next }))?;
        let spent = client.call(DOOR, value!({ "next": next }));
        assert!(spent.is_err_and(|fault| fault.contains("not held")));
        parts += 1;
    }
    joined += part["part"].as_str().ok_or("no last part")?;
    let history: Value = serde_json::from_str(&joined)?;
    assert!(parts > 1 && joined.len() > LINE, "{parts}");
    let rows = history["data"].as_array().ok_or("no rows")?;
    let answer = rows.iter().find(|row| row["type"] == "assistant");
    let answer = answer.ok_or("no answer")?["content"]
        .as_array()
        .ok_or("no content")?;
    assert!(answer.iter().any(|item| item["text"] == long.as_str()));
    // Nothing later in this test need read that answer again.
    let undone = client.door("grapt.session.rewind.preview", value!({"prompts": 1}))?;
    let first = undone["body"]["data"].clone();
    assert_eq!(first["prompt"], lines);
    let typed = rows.iter().find(|row| row["id"] == first["messageID"]);
    assert_eq!(typed.ok_or("no prompt")?["text"], first["prompt"]);
    let cut = value!({"messageID": first["messageID"], "tip": first["tip"]});
    let rewound = client.door("grapt.session.rewind", cut)?;
    assert_eq!(rewound["status"], 200, "{rewound}");

    client.prompt(value!([image]))?;
    client.prompt(value!([text, image]))?;
    let named = format!("{lines}\n\n[Image attached: image]");
    for (prompts, stored) in [(1, named.as_str()), (2, "")] {
        let at = client.door(
            "grapt.session.rewind.preview",
            value!({ "prompts": prompts }),
        )?;
        let at = &at["body"]["data"];
        assert_eq!(at["prompt"], stored, "{at}");
        assert_eq!(client.listed(&at["messageID"])?, at["prompt"]);
    }

    let sizes = client.door("grapt.session.context", Value::Null)?;
    let sizes = &sizes["body"];
    assert!(sizes["model"]["limit"]["context"].is_u64(), "{sizes}");
    assert_eq!(sizes["parts"]["imageCount"], 2, "{sizes}");
    assert_eq!(sizes["tokens"]["total"], 15, "{sizes}");

    for (session, operation) in [
        ("ses_elsewhere", "v2.message.list"),
        (client.session.clone().as_str(), "v2.session.shell"),
    ] {
        let params = value!({"sessionId": session, "operation": operation});
        assert!(client.call(DOOR, params).is_err(), "{session} {operation}");
    }
    client.end();
    let acp = AcpProcess::start(&root, provider.address, ACP_FRAMES);
    let mut client = Client::open(acp, &root, value!({}))?;
    let unknown = client.door("v2.message.list", Value::Null);
    assert!(unknown.is_err_and(|fault| fault.contains("-32601")));
    client.end();
    Ok(())
}

/// A service lost with a rewind in its hands: the client hears that nobody
/// knows, and the service that takes its place says what did happen.
#[cfg(target_os = "linux")]
#[test]
fn a_service_lost_during_a_rewind_leaves_the_truth_to_the_next_preview() -> TestResult {
    let _journey = process_journey_custody();
    let root = root("acp-door-lost");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 500_000);
    let provider = ProviderFixture::start(vec![Script::Success]);
    let mut service = spawn(&root, provider.address);
    let address = await_ready(&root, &mut service);
    let mut command = Command::new(cli_continuity::cli_binary());
    command.args(["acp", "--service"]).arg(&root);
    let acp = AcpProcess::spawn(command, ACP_FRAMES);
    let mut client = Client::open(acp, &root, opted())?;
    client.prompt(value!([{"type": "text", "text": "keep me"}]))?;
    let preview = value!({"prompts": 1});
    let at = client.door("grapt.session.rewind.preview", preview.clone())?;
    let point = &at["body"]["data"];
    let cut = value!({"messageID": point["messageID"], "tip": point["tip"]});

    let signal = |name: &str, pid: u32| {
        let status = Command::new("kill").args([name, &pid.to_string()]).status();
        assert!(status.is_ok_and(|status| status.success()), "{name}");
    };
    signal("-STOP", service.id());
    let killer = thread::spawn(move || {
        // Only once the stopped service has the request waiting for it.
        let arrived = PollDeadline::within(Duration::from_secs(30))
            .poll(Duration::from_millis(5), || {
                unread(address.port()).then_some(())
            });
        service.kill().map(|()| (service, arrived.is_some()))
    });
    let lost = client.door("grapt.session.rewind", cut)?;
    let (mut service, arrived) = killer.join().map_err(|_| "the killer failed")??;
    assert!(arrived, "the rewind never reached the service");
    service.wait()?;
    assert_eq!(lost, value!({"status": null, "outcome": "unknown"}));
    drop(service);
    for stale in ["registration", "registration.elected", "serve-ready.json"] {
        let _ = fs::remove_file(root.join(stale));
    }

    let mut service = spawn(&root, provider.address);
    await_ready(&root, &mut service);
    let again = client.door("grapt.session.rewind.preview", preview)?;
    assert_eq!(again, at, "the rewind was sent twice, or half done");
    client.end();
    service.stop_after_witness(&root);
    Ok(())
}

/// Whether a connection to loopback `port` holds bytes its owner has not read.
#[cfg(target_os = "linux")]
fn unread(port: u16) -> bool {
    let table = fs::read_to_string("/proc/net/tcp").unwrap_or_default();
    let local = format!("0100007F:{port:04X}");
    table.lines().any(|line| {
        let row: Vec<_> = line.split_whitespace().collect();
        let waiting = |queue: &str| !queue.ends_with(":00000000");
        row.get(1) == Some(&local.as_str()) && row.get(3) == Some(&"01") && waiting(row[4])
    })
}
