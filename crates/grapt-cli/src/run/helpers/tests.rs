use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::client::ClientEndpoint;
use crate::run::jsonl::JsonlMessages;
use crate::{BoundedOutput, CliLimits, OutputMode};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// When the run under test was admitted.
const SINCE: f64 = 100.0;

/// One Session as the service holds it, its newest message first.
struct Held {
    id: String,
    parent: &'static str,
    created: f64,
    steps: Vec<Value>,
}

fn held(id: impl Into<String>, parent: &'static str, created: f64, steps: Vec<Value>) -> Held {
    Held {
        id: id.into(),
        parent,
        created,
        steps,
    }
}

fn step(id: &str, created: f64, completed: f64) -> Value {
    json!({"type":"assistant","id":format!("msg_{id}"),"agent":"code",
        "time":{"created":created,"completed":completed},
        "model":{"providerID":"openai","id":"gpt-5"},"content":[{"type":"text","text":"work"}]})
}

fn calling(id: &str, at: f64, tool: &str, input: Value) -> Value {
    let mut step = step(id, at, at + 1.0);
    step["content"] = json!([{"type":"tool","id":format!("call_{id}"),"name":tool,
        "time":{"created":at},"state":{"status":"completed","input":input,"content":[]}}]);
    step
}

/// `value` as the service writes it: what names an object's kind comes first.
fn wire(value: &Value) -> String {
    match value {
        Value::Object(fields) => {
            let mut fields: Vec<_> = fields.iter().collect();
            fields.sort_by_key(|(name, _)| !matches!(name.as_str(), "type" | "status"));
            let fields: Vec<_> = fields
                .iter()
                .map(|(name, value)| format!("{}:{}", json!(name), wire(value)))
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        Value::Array(items) => {
            let items: Vec<_> = items.iter().map(wire).collect();
            format!("[{}]", items.join(","))
        }
        value => value.to_string(),
    }
}

/// What the service does with a message read.
#[derive(Clone, Copy, PartialEq)]
enum Messages {
    Answered,
    /// The connection closes with no answer.
    Dropped,
    /// Nothing is ever answered.
    Stalled,
}

struct Service {
    client: ApiClient,
    held: Arc<Mutex<Vec<Held>>>,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Service {
    async fn start(held: Vec<Held>, messages: Messages) -> TestResult<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}/", listener.local_addr()?);
        let held = Arc::new(Mutex::new(held));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (state, log) = (Arc::clone(&held), Arc::clone(&requests));
        tokio::spawn(async move {
            let mut stalled = Vec::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut raw = Vec::new();
                while !raw.ends_with(b"\r\n\r\n") {
                    match stream.read_u8().await {
                        Ok(byte) => raw.push(byte),
                        Err(_) => break,
                    }
                }
                let head = String::from_utf8_lossy(&raw).into_owned();
                let target = head.split_whitespace().nth(1).unwrap_or_default();
                lock(&log).push(target.to_owned());
                if messages == Messages::Stalled {
                    stalled.push(stream);
                    continue;
                }
                if messages == Messages::Dropped && target.contains("/message") {
                    continue;
                }
                let (status, body) = match answer(&lock(&state), target) {
                    Some(body) => ("200 OK", wire(&body)),
                    None => ("404 Not Found", String::new()),
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });
        let allowance = PASS_ALLOWANCE * 3;
        let client = ApiClient::loopback_within(
            ClientEndpoint::attributed_loopback(&endpoint)?,
            None,
            CliLimits::production(),
            allowance,
            allowance,
        )?;
        Ok(Self {
            client,
            held,
            requests,
        })
    }

    fn requests(&self) -> Vec<String> {
        lock(&self.requests).clone()
    }

    /// One pass, as the ids of the steps it returned under each helper.
    async fn pass(&self, usage: &mut HelperUsage) -> TestResult<(Vec<String>, Unread)> {
        let unread = usage.unread(&self.client, &"ses_root".parse()?).await;
        let mut steps = Vec::new();
        for (helper, rows) in &unread.rows {
            for row in rows {
                let row = serde_json::to_value(row)?;
                assert_eq!(row["content"], json!([]));
                let id = row["id"].as_str().ok_or("step id")?;
                steps.push(format!("{helper}/{id}"));
            }
        }
        Ok((steps, unread))
    }
}

fn lock<T>(held: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    held.lock()
        .unwrap_or_else(|error| panic!("fixture state: {error}"))
}

/// A page of 50 children, or a Session's whole history. A cursor names the
/// parent and how many rows came before.
fn answer(held: &[Held], target: &str) -> Option<Value> {
    if let Some(rest) = target.strip_prefix("/api/session/") {
        let id = rest.strip_suffix("/message")?;
        let session = held.iter().find(|session| session.id == id)?;
        return Some(json!({"data": session.steps, "cursor": {}}));
    }
    let query = target.strip_prefix("/api/session?")?;
    let value = |name: &str| {
        let mut pairs = query.split('&').filter_map(|pair| pair.split_once('='));
        pairs.find(|(key, _)| *key == name).map(|(_, value)| value)
    };
    let (parent, skipped) = match value("cursor") {
        Some(cursor) => cursor.split_once('.')?,
        None => (value("parentID")?, "0"),
    };
    let skipped: usize = skipped.parse().ok()?;
    let mut children: Vec<_> = held.iter().filter(|held| held.parent == parent).collect();
    children.sort_by(|left, right| right.created.total_cmp(&left.created));
    let rows: Vec<_> = children
        .iter()
        .skip(skipped)
        .take(50)
        .map(|child| {
            json!({"id":child.id,"parentID":parent,"projectID":"prj_one","title":"helper",
                "time":{"created":child.created,"updated":child.created},
                "location":{"directory":"/work"}})
        })
        .collect();
    let read = skipped + rows.len();
    let cursor = if read < children.len() {
        json!({"next": format!("{parent}.{read}")})
    } else {
        json!({})
    };
    Some(json!({"data": rows, "cursor": cursor}))
}

/// A run admitted at [`SINCE`] whose own Session completed `step`.
fn after(step: &Value) -> TestResult<HelperUsage> {
    let mut usage = HelperUsage::default();
    usage.begin(SINCE);
    let Message::Assistant(step) = serde_json::from_str(&wire(step))? else {
        return Err("not an assistant step".into());
    };
    usage.observe(&step);
    Ok(usage)
}

fn delegating() -> Value {
    calling("delegate", 105.0, "subagent", json!({"task":"help"}))
}

#[tokio::test]
async fn only_the_helpers_this_run_started_or_continued_are_counted() -> TestResult {
    let mut sessions: Vec<_> = (0..300)
        .map(|n| {
            // Every one is still working for the run that started it.
            let steps = vec![step(&format!("old{n}"), 150.0, 151.0)];
            held(
                format!("ses_old{n}"),
                "ses_root",
                1.0 + f64::from(n) / 10.0,
                steps,
            )
        })
        .collect();
    sessions.push(held(
        "ses_new",
        "ses_root",
        110.0,
        vec![step("new", 111.0, 115.0)],
    ));
    sessions.push(held(
        "ses_nested",
        "ses_new",
        112.0,
        vec![step("nested", 113.0, 114.0)],
    ));
    // An older helper's own helper, made while this run was going.
    sessions.push(held(
        "ses_foreign",
        "ses_old7",
        130.0,
        vec![step("foreign", 131.0, 132.0)],
    ));
    sessions.push(held(
        "ses_continued",
        "ses_root",
        50.0,
        vec![
            step("continued", 121.0, 122.0),
            step("unasked", 104.0, 106.0),
            step("before", 51.0, 52.0),
        ],
    ));
    let service = Service::start(sessions, Messages::Answered).await?;
    let more = json!({"target":"ses_continued","message":"more"});
    let mut usage = after(&calling("more", 120.0, "followup_task", more))?;

    let (steps, unread) = service.pass(&mut usage).await?;
    assert!(unread.failure.is_none(), "{:?}", unread.failure);
    assert_eq!(
        steps,
        [
            "ses_new/msg_new",
            "ses_nested/msg_nested",
            "ses_continued/msg_continued"
        ]
    );
    // A listing and a history for each of the three, and one page of the
    // run's own children, however many older ones there are.
    assert_eq!(service.requests().len(), 7, "{:?}", service.requests());
    Ok(())
}

/// A read holds the newest step first, and the work between two calls to one
/// helper is this run's too.
#[tokio::test]
async fn a_helper_continued_twice_counts_from_the_first_call() -> TestResult {
    let steps = vec![step("second", 131.0, 132.0), step("first", 121.0, 122.0)];
    let helper = held("ses_continued", "ses_root", 50.0, steps);
    let service = Service::start(vec![helper], Messages::Answered).await?;
    let more = json!({"target":"ses_continued","message":"more"});
    let mut usage = after(&calling("again", 130.0, "followup_task", more.clone()))?;
    let first = wire(&calling("more", 120.0, "followup_task", more));
    let Message::Assistant(first) = serde_json::from_str(&first)? else {
        return Err("not an assistant step".into());
    };
    usage.observe(&first);
    let (steps, _) = service.pass(&mut usage).await?;
    assert_eq!(
        steps,
        ["ses_continued/msg_second", "ses_continued/msg_first"]
    );
    Ok(())
}

/// A resumed Session's earlier turns called tools; this run called none, so it
/// has no helper to ask about.
#[tokio::test]
async fn an_earlier_runs_tool_calls_ask_for_no_helpers() -> TestResult {
    let service = Service::start(Vec::new(), Messages::Answered).await?;
    let session: SessionId = "ses_root".parse()?;
    for (calls, asked) in [
        (
            calling("prior", 40.0, "subagent", json!({"task":"help"})),
            0,
        ),
        (delegating(), 1),
    ] {
        let mut messages = JsonlMessages::default();
        messages.begin(SINCE);
        let page = json!({"data":[step("answer", 140.0, 141.0), calls],"cursor":{}});
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut output = BoundedOutput::new(
            &mut stdout,
            &mut stderr,
            OutputMode::Jsonl,
            CliLimits::production(),
        );
        messages
            .publish(
                &service.client,
                &session,
                &serde_json::from_str(&wire(&page))?,
                true,
                &mut output,
            )
            .await?;
        assert_eq!(service.requests().len(), asked, "{:?}", service.requests());
    }
    Ok(())
}

/// A helper made with its parent's conversation, in the very millisecond the
/// parent's last step completed, pays only for its own steps.
#[tokio::test]
async fn a_copied_step_is_not_counted_again() -> TestResult {
    let forked = held(
        "ses_forked",
        "ses_root",
        110.0,
        vec![
            step("own", 110.0, 113.0),
            step("copied_last", 110.0, 110.0),
            step("copied_long", 104.0, 110.0),
            step("copied", 102.0, 103.0),
        ],
    );
    let service = Service::start(vec![forked], Messages::Answered).await?;
    let (steps, _) = service.pass(&mut after(&delegating())?).await?;
    assert_eq!(steps, ["ses_forked/msg_own"]);
    Ok(())
}

#[tokio::test]
async fn each_step_is_returned_once_and_only_newer_ones_follow() -> TestResult {
    let helper = held(
        "ses_new",
        "ses_root",
        110.0,
        vec![step("one", 111.0, 112.0)],
    );
    let service = Service::start(vec![helper], Messages::Answered).await?;
    let mut usage = after(&delegating())?;
    assert_eq!(service.pass(&mut usage).await?.0, ["ses_new/msg_one"]);
    assert!(service.pass(&mut usage).await?.0.is_empty());
    for held in lock(&service.held).iter_mut() {
        held.steps.insert(0, step("two", 112.0, 114.0));
    }
    assert_eq!(service.pass(&mut usage).await?.0, ["ses_new/msg_two"]);
    Ok(())
}

/// A long-lived run remembers a bounded number of helpers, and a step whose
/// mark it dropped still never returns.
#[tokio::test]
async fn what_was_emitted_is_remembered_within_a_bound() -> TestResult {
    let first = held(
        "ses_first",
        "ses_root",
        110.0,
        vec![step("one", 111.0, 112.0)],
    );
    let service = Service::start(vec![first], Messages::Answered).await?;
    let mut usage = after(&delegating())?;
    assert_eq!(service.pass(&mut usage).await?.0, ["ses_first/msg_one"]);
    for n in 0..1_000 {
        let at = 200.0 + f64::from(n);
        let Message::Assistant(step) = serde_json::from_str(&wire(&step("later", at, at + 1.0)))?
        else {
            return Err("not an assistant step".into());
        };
        usage.mark(format!("ses_later{n}").parse()?, &step);
    }
    assert_eq!(usage.emitted.len(), MAX_HELPERS);
    assert!(service.pass(&mut usage).await?.0.is_empty());
    Ok(())
}

#[tokio::test]
async fn a_pass_reads_the_newest_helpers_within_its_bound() -> TestResult {
    let helpers = (0..200).map(|n| {
        let at = 110.0 + f64::from(n);
        let steps = vec![step(&format!("new{n}"), at + 0.1, at + 0.5)];
        held(format!("ses_new{n}"), "ses_root", at, steps)
    });
    let service = Service::start(helpers.collect(), Messages::Answered).await?;
    let (steps, unread) = service.pass(&mut after(&delegating())?).await?;
    assert_eq!(steps.len(), MAX_HELPERS);
    assert_eq!(
        steps.first().map(String::as_str),
        Some("ses_new199/msg_new199")
    );
    assert!(matches!(unread.failure, Some(HelperReadError::Helpers)));
    Ok(())
}

/// One helper the service cannot serve is one gap. A service that stopped
/// answering is not asked again in the same pass.
#[tokio::test]
async fn a_refused_helper_is_skipped_and_a_lost_service_ends_the_pass() -> TestResult {
    let helpers = || {
        ["ses_a", "ses_b", "ses_c"]
            .map(|id| held(id, "ses_root", 110.0, vec![step(id, 111.0, 112.0)]))
            .into()
    };
    let service = Service::start(helpers(), Messages::Answered).await?;
    let gone = json!({"target":"ses_gone","message":"more"});
    let mut usage = after(&calling("more", 120.0, "followup_task", gone))?;
    let (steps, unread) = service.pass(&mut usage).await?;
    assert_eq!(steps.len(), 3);
    assert!(unread
        .failure
        .is_some_and(|error| error.about_one_session()));

    let service = Service::start(helpers(), Messages::Dropped).await?;
    let (steps, unread) = service.pass(&mut after(&delegating())?).await?;
    assert!(steps.is_empty());
    assert!(matches!(unread.failure, Some(HelperReadError::Api(_))));
    // The client retries the one read; no other helper is asked about.
    let mut asked = service.requests();
    asked.dedup();
    assert_eq!(asked.len(), 2, "{asked:?}");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_service_that_stops_answering_holds_a_pass_for_one_allowance() -> TestResult {
    let service = Service::start(Vec::new(), Messages::Stalled).await?;
    let started = Instant::now();
    let (_, unread) = service.pass(&mut after(&delegating())?).await?;
    assert!(matches!(unread.failure, Some(HelperReadError::Deadline)));
    assert!(started.elapsed() < PASS_ALLOWANCE + Duration::from_secs(1));
    assert!(service.requests().len() <= 1);
    Ok(())
}
