//! `grapt.session.context`: what fills a Session's context, measured from
//! what is stored, with no instruction's value and nothing resampled.
use super::*;
use base64::Engine as _;
use serde_json::{json as value, Value};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const SECRET: &str = "PRIVATE_CONTEXT_VALUE";
const ENCRYPTED: usize = 5_000;
/// The one key whose value the instruction inspection shows.
const PUBLIC: &str = "core/instructions";
const PARTS: [&str; 6] = [
    "instructionsBytes",
    "conversationBytes",
    "toolResultsBytes",
    "imageBytes",
    "summaryBytes",
    "opaqueBytes",
];

/// The sizes, once their total is the sum of their parts.
fn context(address: SocketAddr, session: &str) -> Value {
    let path = format!("/api/session/{session}/context");
    let sizes = json(address, "GET", &path, "");
    let parts = PARTS.map(|part| bytes(&sizes, part));
    assert_eq!(bytes(&sizes, "totalBytes"), parts.iter().sum::<u64>());
    sizes
}

#[track_caller]
fn bytes(sizes: &Value, part: &str) -> u64 {
    sizes["parts"][part]
        .as_u64()
        .unwrap_or_else(|| panic!("no {part}: {sizes}"))
}

fn ledger(root: &Path, query: &str) -> TestResult<u64> {
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
    let ledger = rusqlite::Connection::open_with_flags(root.join("database.sqlite3"), flags)?;
    let found: i64 = ledger.query_row(query, [], |row| row.get(0))?;
    Ok(found.try_into()?)
}

fn answered(address: SocketAddr, session: &str, prompt: Value) {
    let path = format!("/api/session/{session}/prompt");
    json(address, "POST", &path, &prompt.to_string());
    permission_residuals::wait_session_idle(address, session);
}

/// The counts the provider gives with [`SUCCESS`].
fn reported() -> Value {
    value!({"input":8,"output":4,"cacheRead":2,"cacheWrite":1,"total":15})
}

/// A provider's opaque reasoning, then the answer whose usage is counted.
fn reasoned() -> Script {
    let item = value!({"type":"reasoning","id":"rs_1","summary":[],
        "encrypted_content":"r".repeat(ENCRYPTED)});
    let done = value!({"type":"response.output_item.done","item":item});
    Script::Raw(format!("data: {done}\n\n{SUCCESS}"))
}

struct Measured {
    root: PathBuf,
    provider: ProviderFixture,
    service: process_fixture::ManagedChild,
    address: SocketAddr,
    session: String,
}

const TEXT: &str = "look,\nthen réad";

impl Measured {
    /// A Session that may read, holds a private entry and has run nothing.
    fn start(root: &Path) -> TestResult<Self> {
        prepare(root, 120_000);
        image_view::configure_responses(root, "openai-responses", true)?;
        fs::write(root.join("AGENTS.md"), "CONTEXT-RULE-ONE")?;
        fs::write(root.join("notes.txt"), text_lines(b'n', 3_000))?;
        let pixels = image::RgbaImage::from_pixel(8, 6, image::Rgba([22, 132, 245, 255]));
        pixels.save(root.join("pixels.png"))?;
        let input = |call, tool, arguments| Script::ToolInput {
            call,
            tool,
            arguments,
        };
        let provider = ProviderFixture::start(vec![
            input("call_look", "view_image", look()),
            input("call_read", "read", read()),
            reasoned(),
            Script::SuccessText("second answer"),
            Script::SuccessText(OBJECTIVE_SUMMARY),
            Script::text_unmetered("third answer"),
        ]);
        let mut service = spawn(root, provider.address);
        let address = await_ready(root, &mut service);
        let session = create(address);
        let preset = format!("/api/session/{session}/preset");
        let (status, _) = request(address, "POST", &preset, r#"{"preset":"inspect"}"#);
        assert_eq!(status, 204);
        let entry = format!("/api/session/{session}/instructions/entries/private-test");
        let secret = value!({ "value": SECRET }).to_string();
        assert_eq!(request(address, "PUT", &entry, &secret).0, 204);
        Ok(Self {
            root: root.to_owned(),
            provider,
            service,
            address,
            session,
        })
    }

    fn sizes(&self) -> Value {
        context(self.address, &self.session)
    }

    fn inspected(&self) -> Value {
        let path = format!("/api/session/{}/instructions/inspect", self.session);
        json(self.address, "GET", &path, "")
    }

    fn post(&self, route: &str, body: &Value) -> Value {
        let path = format!("/api/session/{}/{route}", self.session);
        json(self.address, "POST", &path, &body.to_string())
    }

    /// The stored size of what one tool call returned.
    fn output(&self, call: &str) -> TestResult<u64> {
        let query = format!(
            "SELECT json_extract(data, '$.outcome.output.length') FROM event \
             WHERE type LIKE 'session.tool.terminal.%' AND data LIKE '%{call}%'"
        );
        ledger(&self.root, &query)
    }

    fn results(&self) -> TestResult<u64> {
        let arguments = look().to_string().len() + read().to_string().len();
        Ok(arguments as u64 + self.output("call_read")?)
    }

    /// Each part is the stored size of what it names.
    fn assert_parts(&self, first: &Value) -> TestResult {
        let said =
            format!("{TEXT}\n\n[Image attached: image]Because.Hello from the live provider.");
        assert_eq!(bytes(first, "conversationBytes"), said.len() as u64);
        let results = self.results()?;
        assert!(results > 3_000, "{results}");
        assert_eq!(bytes(first, "toolResultsBytes"), results);
        assert_eq!(first["parts"]["imageCount"], 2);
        let viewed = self.output("call_look")?;
        assert!(bytes(first, "imageBytes") > viewed, "{first}");
        assert!(bytes(first, "opaqueBytes") >= ENCRYPTED as u64, "{first}");
        assert_eq!(bytes(first, "summaryBytes"), 0);
        Ok(())
    }

    /// Key names and sizes, and no value but by its size.
    fn assert_withheld(&self, first: &Value) -> TestResult {
        let listed = first["instructions"].as_array().ok_or("no instructions")?;
        let told = first.to_string();
        assert!(!told.contains(SECRET) && !told.contains("CONTEXT-RULE"));
        let shown = self.inspected();
        let ambient = shown["ambient"].as_str().ok_or("no ambient text")?.len();
        let mut total = 0;
        for entry in listed {
            let (key, size) = (&entry["key"], entry["bytes"].as_u64().ok_or("no size")?);
            assert_eq!(entry["withheld"], key != PUBLIC, "{entry}");
            assert!(key != PUBLIC || size == ambient as u64);
            total += size;
        }
        assert_eq!(bytes(first, "instructionsBytes"), total);
        // The private value is stored with the Session's other entries.
        let entries = listed
            .iter()
            .find(|entry| entry["key"] == "core/session-entries");
        let entries = entries.ok_or("the entry was not captured")?;
        assert!(
            entries["bytes"].as_u64() > Some(SECRET.len() as u64),
            "{entries}"
        );
        Ok(())
    }
}

fn look() -> Value {
    value!({"path":"pixels.png"})
}

fn read() -> Value {
    value!({"path":"notes.txt"})
}

#[test]
fn a_session_is_measured_from_what_is_stored_and_nothing_else() -> TestResult {
    let _journey = process_journey_custody();
    let root = root("context-sizes");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    let mut held = Measured::start(&root)?;
    let inventory = json(held.address, "GET", "/api/model", "");
    let limit = &inventory["data"][0]["limit"]["context"];
    assert!(limit.as_u64() > Some(0), "{inventory}");
    let model = value!({"providerID":"openai","modelID":"gpt-live","limit":{"context":limit}});
    let before = held.sizes();
    assert_eq!(before["model"], model);
    assert_eq!(before["captured"], false);
    assert_eq!(before["instructions"], value!([]));
    assert_eq!(before["tokens"], Value::Null, "counted before any answer");
    assert_eq!(bytes(&before, "totalBytes"), 0);

    let encoded =
        base64::engine::general_purpose::STANDARD.encode(fs::read(root.join("pixels.png"))?);
    let image = value!([{"uri": format!("data:image/png;base64,{encoded}")}]);
    answered(
        held.address,
        &held.session,
        value!({"text": TEXT, "files": image}),
    );
    let first = held.sizes();
    assert_eq!(first["model"], model);
    assert_eq!(first["captured"], true);
    assert_eq!(first["tokens"], reported());
    held.assert_parts(&first)?;
    held.assert_withheld(&first)?;

    // Asking changes nothing, and a file changed since is not read again.
    fs::write(
        root.join("AGENTS.md"),
        "CONTEXT-RULE-TWO, and longer than it was",
    )?;
    let events = ledger(&root, "SELECT COUNT(*) FROM event")?;
    assert_eq!(held.sizes(), first);
    assert_eq!(ledger(&root, "SELECT COUNT(*) FROM event")?, events);
    held.service.stop_after_witness(&root);
    Ok(())
}

/// What a rewind hides is not counted, and a compaction leaves its summary in
/// place of what it covers.
#[test]
fn only_what_is_still_in_context_is_measured() -> TestResult {
    let _journey = process_journey_custody();
    let root = root("context-visible");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    let mut held = Measured::start(&root)?;
    answered(held.address, &held.session, value!({ "text": TEXT }));
    let first = held.sizes();
    answered(held.address, &held.session, value!({"text": "again"}));
    let second = held.sizes();
    let more = bytes(&second, "conversationBytes") - bytes(&first, "conversationBytes");
    assert_eq!(more, "againsecond answer".len() as u64);
    assert_ne!(second["tokens"], first["tokens"]);

    let at = held.post("rewind/preview", &value!({"prompts": 1}));
    let cut = value!({"messageID": at["data"]["messageID"], "tip": at["data"]["tip"]});
    held.post("rewind", &cut);
    let after = held.sizes();
    for part in &PARTS[1..] {
        assert_eq!(bytes(&after, part), bytes(&first, part), "{part}");
    }
    assert_eq!(after["tokens"], reported());
    // The next turn captures the instructions anew; until then there are none.
    assert_eq!(after["captured"], false);
    assert_eq!(held.inspected()["captured"], false);
    assert_eq!(bytes(&after, "instructionsBytes"), 0);

    held.post("compact", &value!({}));
    answered(held.address, &held.session, value!({"text": "go on"}));
    wait_calls(&held.provider.calls, 6);
    let compacted = held.sizes();
    assert_eq!(compacted["tokens"], Value::Null, "counted by nobody");
    assert!(bytes(&compacted, "summaryBytes") >= OBJECTIVE_SUMMARY.len() as u64);
    let results = bytes(&compacted, "toolResultsBytes");
    assert!(results < held.results()?, "{compacted}");
    assert!(
        bytes(&compacted, "totalBytes") < bytes(&first, "totalBytes"),
        "{compacted}"
    );
    held.service.stop_after_witness(&root);
    Ok(())
}

/// A limit no catalog states is null, whatever the model's name suggests, and
/// an answer whose provider counted nothing has no counts.
#[test]
fn what_nobody_reported_is_null() -> TestResult {
    let _journey = process_journey_custody();
    let root = root("context-unreported");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 120_000);
    local_inventory::configure(&root, Some(200_000))?;
    let said = value!({"choices":[{"index":0,"delta":{"content":"unmetered"}}]});
    let done = value!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
    let answer = format!("data: {said}\n\ndata: {done}\n\ndata: [DONE]\n\n");
    let provider = ProviderFixture::start(vec![Script::Raw(answer)]);
    let mut service = spawn(&root, provider.address);
    let address = await_ready(&root, &mut service);
    let session = create(address);
    answered(address, &session, value!({"text": "hi"}));
    let sizes = context(address, &session);
    let stated = value!({"providerID":"vllm","modelID":"qwen3.8-27b","limit":{"context":200_000}});
    assert_eq!(sizes["model"], stated);
    assert_eq!(sizes["tokens"], Value::Null, "{sizes}");
    assert_eq!(
        bytes(&sizes, "conversationBytes"),
        "hiunmetered".len() as u64
    );
    // Listed by its server without a limit, which the model list shows as 0.
    let silent = value!({"model": {"providerID": "vllm", "id": "unannounced-model"}});
    let silent = json(address, "POST", "/api/session", &silent.to_string());
    let sizes = context(address, silent["data"]["id"].as_str().ok_or("no session")?);
    let unstated =
        value!({"providerID":"vllm","modelID":"unannounced-model","limit":{"context":null}});
    assert_eq!(sizes["model"], unstated);
    let absent = request(address, "GET", "/api/session/ses_absent/context", "");
    assert_eq!(absent.0, 404);
    service.stop_after_witness(&root);
    Ok(())
}
