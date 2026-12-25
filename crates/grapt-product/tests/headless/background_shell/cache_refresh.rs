//! While a Session waits, for a background command, a call of its turn or the
//! end of a long answer, its provider is asked, just before its cache expires,
//! to read the same prompt again: only while that is cheaper than writing it
//! once more, under the turn's own budget, and never in the way of what follows.
use super::*;
use tokio::time::Instant;

/// Changes the service's own files before it starts.
type Profile<'a> = &'a dyn Fn(&Path);

/// How soon after each request the next read of its prompt is due here.
const DUE: (&str, &str) = ("GRAPT_TESTKIT_CACHE_REFRESH_MS", "250");
/// Several times as long as a read that is owed takes to arrive.
const SETTLED: Duration = Duration::from_millis(1_500);
const SONNET: &str = "claude-sonnet-4-6";
const OPUS: &str = "claude-opus-5-5";
/// What the provider answers a read of the cache. Nobody may ever see it.
const UNHEARD: &str = "UNHEARD REFRESH ANSWER";

/// Input tokens as Anthropic counts them: fresh, read and written.
fn usage(fresh: u64, read: u64, written: u64) -> serde_json::Value {
    serde_json::json!({"input_tokens":fresh, "cache_read_input_tokens":read,
        "cache_creation_input_tokens":written})
}

/// 100k tokens read from the cache.
fn warm() -> serde_json::Value {
    usage(0, 100_000, 0)
}

fn text(answer: &str, usage: serde_json::Value) -> Script {
    anthropic_text(answer, usage)
}

fn unheard(usage: serde_json::Value) -> Script {
    text(UNHEARD, usage)
}

fn call(tool: &str, input: serde_json::Value, usage: serde_json::Value) -> Script {
    let call = serde_json::json!({"type":"tool_use","id":"toolu_build","name":tool,"input":input});
    Script::Raw(anthropic_stream(&[call], "tool_use", usage))
}

/// The call that leaves its command running until the test releases it.
fn build(usage: serde_json::Value) -> Script {
    let input = serde_json::json!({"command":held(0),"run_in_background":true});
    call("Bash", input, usage)
}

/// The call that waits for the same command.
fn build_in_turn(usage: serde_json::Value) -> Script {
    call("Bash", serde_json::json!({"command":held(0)}), usage)
}

/// An answer that has begun, and ends once the test releases it.
fn long(answer: &str, usage: serde_json::Value) -> (Script, Arc<Barrier>) {
    let block = serde_json::json!({"type":"text","text":answer});
    let stream = anthropic_stream(&[block], "end_turn", usage);
    let begun = stream.find("\n\n").map_or(0, |end| end + 2);
    let (begun, rest) = stream.split_at(begun);
    let release = Arc::new(Barrier::new(2));
    let script = Script::HeldTail {
        parts: [begun.to_owned(), rest.to_owned()],
        release: Arc::clone(&release),
    };
    (script, release)
}

/// An answer that never comes, and the signal that it was asked for.
fn unanswered() -> (Script, Arc<Barrier>) {
    let entered = Arc::new(Barrier::new(2));
    let script = Script::HeldRaw {
        body: String::new(),
        entered: Arc::clone(&entered),
        release: Arc::new(Barrier::new(2)),
    };
    (script, entered)
}

/// The profile offers `model`, with its bundled rates when it has any.
fn offer(root: &Path, model: &str, cost: Option<serde_json::Value>) {
    for name in ["model-catalog.json", "anthropic-account-models.json"] {
        let path = root.join(name);
        let text = fs::read_to_string(&path).unwrap_or_else(|error| panic!("{name}: {error}"));
        let mut value: serde_json::Value =
            serde_json::from_str(&text.replace("claude-live", model))
                .unwrap_or_else(|error| panic!("{name}: {error}"));
        if let Some(cost) = cost.as_ref().filter(|_| name == "model-catalog.json") {
            value["anthropic"]["models"][model]["cost"] = cost.clone();
        }
        fs::write(&path, value.to_string()).unwrap_or_else(|error| panic!("{name}: {error}"));
    }
}

fn sonnet(root: &Path) {
    let cost = serde_json::json!({"input":3,"output":15,"cache_read":0.3,"cache_write":3.75});
    offer(root, SONNET, Some(cost));
}

/// The user asks for hour-long caching of headless Sessions too.
fn for_an_hour(root: &Path) {
    sonnet(root);
    let path = root.join("grapt.jsonc");
    let text = fs::read_to_string(&path).unwrap_or_else(|error| panic!("config: {error}"));
    let mut config: serde_json::Value =
        serde_json::from_str(&text).unwrap_or_else(|error| panic!("config: {error}"));
    config["prompt_cache_ttl"] = "1h".into();
    fs::write(&path, config.to_string()).unwrap_or_else(|error| panic!("config: {error}"));
}

fn refreshing(label: &str, profile: impl FnOnce(&Path), scripts: Vec<Script>) -> Journey {
    start_with(label, true, &[DUE], profile, scripts)
}

/// The same, with a read due within a turn each time the test permits one.
fn refreshing_in_turn(label: &str, profile: Profile<'_>, scripts: Vec<Script>) -> Journey {
    let due = [("GRAPT_TESTKIT_CACHE_REFRESH_PERMITS", "1"), DUE];
    start_with(label, true, &due, profile, scripts)
}

impl Journey {
    fn request(&self, call: usize) -> serde_json::Value {
        serde_json::from_str(&self.body(call)).unwrap_or_else(|error| panic!("{error}"))
    }

    /// The read that is next in a running turn is due, and has been considered.
    fn permit(&self) {
        let permit = self.layout.service.join("cache-refresh-permit");
        fs::write(&permit, "").unwrap_or_else(|error| panic!("permit: {error}"));
        let wait = PollDeadline::new();
        while permit.exists() {
            assert!(wait.pending(), "no turn waits to read its prompt again");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// A Session whose turn has sent its first `calls` requests.
    fn turn(&self, calls: usize) -> String {
        let session = create(self.address);
        context_quality::select_anthropic_model(self.address, &session, SONNET);
        self.prompt(&session, "build", None);
        polling::wait_calls(&self.provider.calls, calls);
        session
    }

    /// A Session on `model` that parks on its command.
    fn park(&self, model: &str) -> String {
        let session = create(self.address);
        context_quality::select_anthropic_model(self.address, &session, model);
        self.prompt(&session, "build", None);
        assert_eq!(self.parked(), session);
        session
    }

    /// `grapt run` with `arguments`, and what `during` does while it waits.
    fn run<T>(
        &self,
        arguments: &[&str],
        during: impl FnOnce(&std::thread::ScopedJoinHandle<'_, cli_continuity::CliRun>) -> T,
    ) -> (cli_continuity::CliRun, T) {
        self.run_model(SONNET, arguments, during)
    }

    fn run_model<T>(
        &self,
        model_id: &str,
        arguments: &[&str],
        during: impl FnOnce(&std::thread::ScopedJoinHandle<'_, cli_continuity::CliRun>) -> T,
    ) -> (cli_continuity::CliRun, T) {
        let service = self.layout.service.to_str();
        let service = service.unwrap_or_else(|| panic!("path"));
        let model = format!("anthropic/{model_id}");
        let mut all = vec!["run", "--service", service, "--jsonl", "--model", &model];
        all.extend(arguments);
        thread::scope(|scope| {
            let run = scope.spawn(|| cli_continuity::cli(&self.layout.workspace, &all));
            let seen = during(&run);
            let run = run.join().unwrap_or_else(|_| panic!("grapt run panicked"));
            (run, seen)
        })
    }

    fn settles_at(&self, calls: usize) {
        polling::wait_calls(&self.provider.calls, calls);
        thread::sleep(SETTLED);
        assert_eq!(self.calls(), calls);
    }

    /// The wake follows at once, though a read may still be out.
    fn wakes_at_once(&self, session: &str, calls: usize) {
        let released = Instant::now();
        self.release();
        polling::wait_calls(&self.provider.calls, calls);
        assert!(
            released.elapsed() < Duration::from_secs(10),
            "the wake waited"
        );
        permission_residuals::wait_session_idle(self.address, session);
        assert_eq!(self.calls(), calls);
    }

    /// The recorded starts and ends of the reads of `session`.
    fn reads(&self, session: &str) -> (i64, i64) {
        let count = |db: &rusqlite::Connection, kind: &str| {
            db.query_row(
                "SELECT COUNT(*) FROM event WHERE aggregate_id = ?1 AND type = ?2",
                [session, kind],
                |row| row.get(0),
            )
        };
        rusqlite::Connection::open(self.layout.service.join("database.sqlite3"))
            .and_then(|db| {
                Ok((
                    count(&db, "session.cache.refresh.started.1")?,
                    count(&db, "session.cache.refresh.ended.1")?,
                ))
            })
            .unwrap_or_else(|error| panic!("reads: {error}"))
    }

    fn cost(&self, session: &str) -> (f64, String) {
        let row = json(self.address, "GET", &format!("/api/session/{session}"), "");
        let cost = row["data"]["cost"].as_f64().unwrap_or_default();
        let status = row["data"]["costStatus"].as_str().unwrap_or_default();
        (cost, status.to_owned())
    }
}

/// The lifetimes the conversation breakpoints of `body` ask for.
fn conversation_ttls(body: &serde_json::Value) -> Vec<serde_json::Value> {
    let messages = body["messages"].as_array().into_iter().flatten();
    let blocks = messages.flat_map(|message| message["content"].as_array().into_iter().flatten());
    let markers = blocks.filter_map(|block| block.get("cache_control"));
    markers.map(|marker| marker["ttl"].clone()).collect()
}

/// `read` is `sent` again, but for the length of its answer.
fn assert_same_prompt(read: &serde_json::Value, sent: &serde_json::Value) {
    assert_eq!(read["max_tokens"], 1);
    assert_ne!(sent["max_tokens"], 1);
    let mut expected = sent.clone();
    expected["max_tokens"] = 1.into();
    assert_eq!(*read, expected);
    assert_eq!(read.to_string(), expected.to_string());
}

/// `next` extends the conversation of `sent` by its answer and what followed.
fn added(next: &serde_json::Value, sent: &serde_json::Value) -> Vec<serde_json::Value> {
    let [next, sent] = [next, sent].map(|body| context_quality::unmarked(body.clone()));
    for field in ["model", "tools", "system", "max_tokens"] {
        assert_eq!(next[field], sent[field], "{field}");
    }
    let [next, sent] = [&next, &sent].map(|body| {
        let messages = body["messages"].as_array().cloned();
        messages.unwrap_or_else(|| panic!("no messages in {body}"))
    });
    assert_eq!(next[..sent.len()], sent[..]);
    let added = next[sent.len()..].to_vec();
    assert_eq!(added[0]["role"], "assistant", "{added:?}");
    assert!(added[1..].iter().all(|message| message["role"] == "user"));
    assert!(!serde_json::json!(added).to_string().contains(UNHEARD));
    added
}

/// The wake continues the conversation as it stood when the Session parked.
fn assert_undisturbed(woken: &serde_json::Value, parked: &serde_json::Value, answer: &str) {
    let added = added(woken, parked);
    assert!(added[0].to_string().contains(answer), "{added:?}");
    let news = serde_json::json!(added[1..]).to_string();
    assert!(news.contains("Background command "), "{news}");
}

/// The turn goes on from the call it made last with what that returned.
fn assert_continued(next: &serde_json::Value, sent: &serde_json::Value, result: &str) {
    let added = added(next, sent);
    assert!(added[0].to_string().contains("toolu_build"), "{added:?}");
    assert!(added[1].to_string().contains(result), "{added:?}");
}

/// A headless Session is pinned to five minutes, and what waits longer than
/// that is read again as it was sent: the same bytes, markers and lifetime.
#[test]
fn a_parked_headless_session_reads_its_five_minute_prompt_again_unchanged() {
    let _journey = process_journey_custody();
    let mut scripts = vec![build(warm()), text("It is running.", warm())];
    scripts.extend([unheard(warm()), unheard(warm())]);
    let (unanswered, third) = unanswered();
    scripts.extend([unanswered, text("The build passed.", warm())]);
    let journey = refreshing("cache-refresh-headless", sonnet, scripts);
    // Only the conversation is cached for five minutes here, so it must
    // outweigh the tools for its loss to matter.
    let task = format!("build {}", "all of it, ".repeat(5_000));
    let (ran, ()) = journey.run(&["--prompt", &task], |run| {
        let _ = third.wait();
        assert!(!run.is_finished());
        journey.release();
    });
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert!(ran.stdout.contains("The build passed."), "{}", ran.stdout);
    assert!(!ran.stdout.contains(UNHEARD), "{}", ran.stdout);
    assert_eq!(journey.calls(), 6);
    let parked = journey.request(2);
    let ttls = conversation_ttls(&parked);
    assert!(!ttls.is_empty() && ttls.iter().all(serde_json::Value::is_null));
    for read in 3..=5 {
        assert_same_prompt(&journey.request(read), &parked);
    }
    assert_undisturbed(&journey.request(6), &parked, "It is running.");
    let session = ran.receipt()["session"].as_str().map(str::to_owned);
    let session = session.unwrap_or_else(|| panic!("no session"));
    let page = json(
        journey.address,
        "GET",
        &format!("/api/session/{session}/message?order=asc"),
        "",
    );
    assert!(!page.to_string().contains(UNHEARD), "{page}");
    let assistants = page["data"].as_array().into_iter().flatten();
    let assistants = assistants.filter(|row| row["type"] == "assistant");
    // One for each request the Session itself made: the call and two answers.
    assert_eq!(assistants.count(), 3, "{page}");
    // The third read was cut by the wake, so its bill is not known.
    assert_eq!(journey.reads(&session), (3, 2));
    assert_eq!(journey.turns(&session), 2);
    journey.finish();
}

/// Reads stop where their total would reach what one expiry costs, at each
/// model's own rates, and every one is counted in the Session's cost.
#[test]
fn reads_stop_where_the_models_own_rates_say_one_expiry_is_cheaper() {
    let _journey = process_journey_custody();
    // 100k cached and 20k fresh tokens, in dollars:
    // Sonnet reads for $0.03 + $0.06 and rewrites for $0.60: 6 reads.
    // Opus reads for $0.02 + $0.08 and rewrites for $0.80: 7 reads.
    let opus = |root: &Path| {
        let cost = serde_json::json!({"input":4,"output":20,"cache_read":0.2,"cache_write":5});
        offer(root, OPUS, Some(cost));
    };
    let profiles: [(&str, Profile<'_>, usize, f64); 2] =
        [(SONNET, &sonnet, 6, 0.090_045), (OPUS, &opus, 7, 0.100_06)];
    for (model, profile, reads, call) in profiles {
        let used = || usage(20_000, 100_000, 0);
        let mut scripts = vec![build(used()), text("It is running.", used())];
        scripts.extend((0..reads).map(|_| unheard(used())));
        scripts.push(text("It passed.", used()));
        let journey = refreshing(&format!("cache-refresh-{model}"), profile, scripts);
        let session = journey.park(model);
        journey.settles_at(2 + reads);
        let parked = journey.request(2);
        assert!(conversation_ttls(&parked).iter().all(|ttl| ttl == "1h"));
        for read in 3..3 + reads {
            assert_same_prompt(&journey.request(read), &parked);
        }
        let (spent, status) = journey.cost(&session);
        // Every answer bills three output tokens.
        assert_eq!(status, "catalog-api-estimate");
        let expected = call * (2 + reads) as f64;
        assert!((spent - expected).abs() < 1e-6, "{spent} for {expected}");
        journey.wakes_at_once(&session, 3 + reads);
        assert_undisturbed(&journey.request(3 + reads), &parked, "It is running.");
        let recorded = i64::try_from(reads).unwrap_or(-1);
        assert_eq!(journey.reads(&session), (recorded, recorded));
        journey.finish();
    }
}

/// A read that found the prompt expired paid what it was to save, and one the
/// provider refuses is not tried again. The command goes on either way.
#[test]
fn a_read_that_misses_or_is_refused_is_the_last() {
    let _journey = process_journey_custody();
    let refused = Script::Refused {
        status: 529,
        body: r#"{"type":"error","error":{"type":"overloaded_error","message":"no"}}"#,
    };
    for (label, answer) in [
        ("missed", unheard(usage(0, 0, 100_000))),
        ("refused", refused),
    ] {
        let scripts = vec![
            build(warm()),
            text("It is running.", warm()),
            answer,
            text("It passed.", warm()),
        ];
        let journey = refreshing(&format!("cache-refresh-{label}"), sonnet, scripts);
        let session = journey.park(SONNET);
        journey.settles_at(3);
        journey.wakes_at_once(&session, 4);
        assert_undisturbed(&journey.request(4), &journey.request(2), "It is running.");
        assert_eq!(journey.reads(&session), (1, 1), "{label}");
        assert_eq!(journey.cost(&session).1, "catalog-api-estimate", "{label}");
        journey.finish();
    }
}

/// A read must fit the budget beside what was spent, at the dearest it could
/// bill. One that does not is skipped, and the command still wakes its run.
#[test]
fn a_budget_without_room_for_a_read_skips_it_and_the_command_still_wakes() {
    let _journey = process_journey_custody();
    let scripts = vec![
        build(warm()),
        text("It is running.", warm()),
        text("The build passed.", warm()),
    ];
    let journey = refreshing("cache-refresh-tight", for_an_hour, scripts);
    // Two answers cost $0.06; a read may bill $0.60 if its prompt expired.
    let arguments = ["--max-budget-usd", "0.65", "--prompt", "build"];
    let (ran, ()) = journey.run(&arguments, |_| {
        journey.parked();
        journey.settles_at(2);
        journey.release();
    });
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert!(ran.stdout.contains("The build passed."), "{}", ran.stdout);
    assert_eq!(journey.calls(), 3);
    journey.finish();
}

/// What the reads billed is spent from the budget of the run they serve: the
/// woken turn stops at a limit it would not have reached without them.
#[test]
fn a_budget_pays_for_the_reads_and_the_woken_turn_spends_what_is_left() {
    let _journey = process_journey_custody();
    // $0.18 a call: $0.03 for 100k read and $0.15 for 50k fresh. Three reads
    // cost $0.54, less than the $0.57 an expiry would.
    let used = || usage(50_000, 100_000, 0);
    let scripts = vec![
        build(used()),
        text("It is running.", used()),
        unheard(used()),
        unheard(used()),
        unheard(used()),
        // $0.78 of fresh input. With $0.90 spent before, that passes $1.65.
        context_quality::anthropic_read("toolu_read", "notes.txt", usage(260_000, 0, 0)),
        text("must not run past the limit", used()),
    ];
    let journey = refreshing("cache-refresh-budget", for_an_hour, scripts);
    fs::write(journey.layout.workspace.join("notes.txt"), "notes\n")
        .unwrap_or_else(|error| panic!("notes: {error}"));
    let arguments = ["--max-budget-usd", "1.65", "--prompt", "build"];
    let (ran, session) = journey.run(&arguments, |_| {
        let session = journey.parked();
        journey.settles_at(5);
        journey.release();
        session
    });
    assert_ne!(ran.code, Some(0), "{}", ran.stdout);
    assert!(
        format!("{}{}", ran.stdout, ran.stderr).contains("USD budget reached"),
        "{}\n{}",
        ran.stdout,
        ran.stderr
    );
    assert_eq!(journey.calls(), 6);
    assert_eq!(journey.reads(&session), (3, 3));
    journey.finish();
}

/// What the Session does next while a read of its prompt is unanswered.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Next {
    Wake,
    Prompt,
    Stop,
    Shutdown,
}

/// Nothing waits for a read that is out: it is closed, and its one place on
/// the transport is free for the turn that follows.
#[test]
fn whatever_comes_next_cuts_a_read_that_is_out() {
    let _journey = process_journey_custody();
    for next in [Next::Wake, Next::Prompt, Next::Stop, Next::Shutdown] {
        let (unanswered, entered) = unanswered();
        let scripts = vec![
            build(warm()),
            text("It is running.", warm()),
            unanswered,
            text("Next.", warm()),
        ];
        let label = format!("cache-refresh-cut-{next:?}").to_lowercase();
        let one_place = |root: &Path| {
            sonnet(root);
            provider_profile::one_provider_slot(root);
        };
        let journey = refreshing(&label, one_place, scripts);
        let session = journey.park(SONNET);
        let _ = entered.wait();
        let began = Instant::now();
        match next {
            Next::Wake => journey.wakes_at_once(&session, 4),
            Next::Prompt => {
                journey.prompt(&session, "how is it going?", None);
                polling::wait_calls(&journey.provider.calls, 4);
                assert!(journey.body(4).contains("how is it going?"));
            }
            Next::Stop => {
                stop(journey.address, &session, "{}");
                assert_idle(journey.address, &session);
                journey.settles_at(3);
                journey.prompt(&session, "go on", None);
                polling::wait_calls(&journey.provider.calls, 4);
                permission_residuals::wait_session_idle(journey.address, &session);
            }
            Next::Shutdown => {}
        }
        if next != Next::Shutdown {
            assert_eq!(journey.reads(&session), (1, 0), "{next:?}");
            assert_eq!(journey.cost(&session).1, "catalog-api-subtotal");
        }
        journey.finish();
        assert!(began.elapsed() < Duration::from_secs(20), "{next:?} waited");
    }
}

/// A read that is due, but not out yet, is never sent once a turn began or the
/// Session was stopped.
#[test]
fn a_turn_or_a_stop_before_a_read_is_due_sends_none() {
    let _journey = process_journey_custody();
    for stopped in [false, true] {
        let scripts = vec![
            build(warm()),
            text("It is running.", warm()),
            text("It passed.", warm()),
        ];
        let label = format!("cache-refresh-pending-{stopped}");
        let due = ("GRAPT_TESTKIT_CACHE_REFRESH_MS", "3000");
        let journey = start_with(&label, true, &[due], sonnet, scripts);
        let session = journey.park(SONNET);
        if stopped {
            stop(journey.address, &session, "{}");
            assert_idle(journey.address, &session);
        } else {
            journey.wakes_at_once(&session, 3);
        }
        thread::sleep(Duration::from_millis(3_500));
        assert_eq!(journey.calls(), if stopped { 2 } else { 3 });
        assert_eq!(journey.reads(&session), (0, 0));
        journey.finish();
    }
}

/// Only a prompt that is known to be cached, on a route and model whose rates
/// show a saving, is read again.
#[test]
fn a_prompt_with_nothing_to_save_is_never_read_again() {
    let _journey = process_journey_custody();
    let no_saving = |root: &Path| {
        let cost = serde_json::json!({"input":3,"output":15,"cache_read":3.0,"cache_write":3.0});
        offer(root, "claude-live", Some(cost));
    };
    let manual = |root: &Path| {
        let cost = serde_json::json!({"input":3,"output":15,"cache_read":0.3,"cache_write":3.75});
        offer(root, "claude-sonnet-4-5", Some(cost));
    };
    let profiles: [(&str, &str, Profile<'_>, serde_json::Value); 3] = [
        // Below the provider's minimum, nothing is read or written.
        ("uncached", SONNET, &sonnet, usage(900, 0, 0)),
        // Rates where a read saves nothing over a write.
        ("no-saving", "claude-live", &no_saving, warm()),
        // Its thinking budget cannot fit in one token.
        ("manual-thinking", "claude-sonnet-4-5", &manual, warm()),
    ];
    for (label, model, profile, used) in profiles {
        let scripts = vec![
            build(used.clone()),
            text("It is running.", used.clone()),
            text("It passed.", used),
        ];
        let journey = refreshing(&format!("cache-refresh-{label}"), profile, scripts);
        let session = journey.park(model);
        journey.settles_at(2);
        journey.wakes_at_once(&session, 3);
        assert_eq!(journey.reads(&session), (0, 0), "{label}");
        journey.finish();
    }
    // Another provider's route caches by its own rules.
    let scripts = vec![
        shell(serde_json::json!({"command":held(0),"run_in_background":true})),
        Script::Success,
        Script::Success,
    ];
    let journey = refreshing("cache-refresh-responses", sonnet, scripts);
    let session = create(journey.address);
    journey.prompt(&session, "build", None);
    assert_eq!(journey.parked(), session);
    journey.settles_at(2);
    journey.wakes_at_once(&session, 3);
    assert_eq!(journey.reads(&session), (0, 0));
    journey.finish();
}

/// A call that outlasts the cache keeps the prompt of its turn cached: the
/// same bytes, as often as pays and no more, and the next request goes on from
/// the call as if nothing had been read.
#[test]
fn a_long_call_keeps_the_prompt_of_its_turn_cached() {
    let _journey = process_journey_custody();
    // $0.141 a read, against $0.399 for an expiry.
    let used = || usage(40_000, 70_000, 0);
    let scripts = vec![
        build_in_turn(used()),
        unheard(used()),
        unheard(used()),
        text("The build passed.", used()),
    ];
    let journey = refreshing_in_turn("cache-refresh-call", &sonnet, scripts);
    let session = journey.turn(1);
    for calls in [2, 3] {
        journey.permit();
        polling::wait_calls(&journey.provider.calls, calls);
    }
    journey.permit();
    journey.settles_at(3);
    let sent = journey.request(1);
    assert_same_prompt(&journey.request(2), &sent);
    assert_same_prompt(&journey.request(3), &sent);
    journey.wakes_at_once(&session, 4);
    assert_continued(&journey.request(4), &sent, "FINISHED");
    assert_eq!(journey.reads(&session), (2, 2));
    assert_eq!(journey.turns(&session), 1);
    let (spent, status) = journey.cost(&session);
    assert_eq!(status, "catalog-api-estimate");
    assert!((spent - 4.0 * 0.141_045).abs() < 1e-6, "{spent}");
    let path = format!("/api/session/{session}/message?order=asc");
    let page = json(journey.address, "GET", &path, "").to_string();
    assert!(page.contains("The build passed.") && !page.contains(UNHEARD));
    journey.finish();
}

/// A lifetime counts from when its request began, so an answer can outlast the
/// prompt it was asked with. Reads made meanwhile and while its Session is
/// parked afterwards are of one prompt, and pay for one expiry together.
#[test]
fn a_long_answer_keeps_its_prompt_cached_and_shares_its_reads_with_the_wait_after_it() {
    let _journey = process_journey_custody();
    let used = || usage(40_000, 70_000, 0);
    let (answer, finish) = long("It is running.", used());
    let scripts = vec![
        build(used()),
        answer,
        unheard(used()),
        unheard(used()),
        text("It passed.", used()),
    ];
    let journey = refreshing_in_turn("cache-refresh-answer", &sonnet, scripts);
    let session = journey.turn(2);
    journey.permit();
    polling::wait_calls(&journey.provider.calls, 3);
    let _ = finish.wait();
    assert_eq!(journey.parked(), session);
    journey.settles_at(4);
    let sent = journey.request(2);
    assert_same_prompt(&journey.request(3), &sent);
    assert_same_prompt(&journey.request(4), &sent);
    journey.wakes_at_once(&session, 5);
    assert_undisturbed(&journey.request(5), &sent, "It is running.");
    assert_eq!(journey.reads(&session), (2, 2));
    journey.finish();
}

/// A turn that waits for its subagent and the subagent's own long answer each
/// keep the prompt of their own Session cached.
#[test]
fn a_turn_and_the_subagent_it_waits_for_each_keep_their_own_prompt_cached() {
    let _journey = process_journey_custody();
    let used = || usage(40_000, 70_000, 0);
    let (answer, finish) = long("Built.", used());
    let delegate = serde_json::json!({"prompt":"build it"});
    let mut scripts = vec![call("Agent", delegate, used()), answer];
    scripts.extend((0..4).map(|_| unheard(used())));
    scripts.push(text("The build passed.", used()));
    let journey = refreshing_in_turn("cache-refresh-subagent", &sonnet, scripts);
    let session = journey.turn(2);
    // Either Session may take a permit: each reads twice, then finds that a
    // third read would not pay.
    for _ in 0..6 {
        journey.permit();
    }
    journey.settles_at(6);
    let (parent, child) = (journey.request(1), journey.request(2));
    let of = |sent: &serde_json::Value| {
        let mut read = sent.clone();
        read["max_tokens"] = 1.into();
        (3..=6)
            .filter(|call| journey.request(*call) == read)
            .count()
    };
    assert_eq!((of(&parent), of(&child)), (2, 2));
    let _ = finish.wait();
    polling::wait_calls(&journey.provider.calls, 7);
    permission_residuals::wait_session_idle(journey.address, &session);
    assert_continued(&journey.request(7), &parent, "Built.");
    assert_eq!(journey.reads(&session), (2, 2));
    journey.finish();
}

/// The end of the call, or a stop, closes a read that is out. The next request
/// needs the one place on the transport it held.
#[test]
fn the_end_of_a_long_call_cuts_a_read_that_is_out() {
    let _journey = process_journey_custody();
    let one_place = |root: &Path| {
        sonnet(root);
        provider_profile::one_provider_slot(root);
    };
    for stopped in [false, true] {
        let (unanswered, entered) = unanswered();
        let scripts = vec![build_in_turn(warm()), unanswered, text("Next.", warm())];
        let label = format!("cache-refresh-call-cut-{stopped}");
        let journey = refreshing_in_turn(&label, &one_place, scripts);
        let session = journey.turn(1);
        journey.permit();
        let _ = entered.wait();
        if stopped {
            stop(journey.address, &session, "{}");
            assert_idle(journey.address, &session);
            journey.settles_at(2);
            journey.prompt(&session, "go on", None);
            polling::wait_calls(&journey.provider.calls, 3);
            permission_residuals::wait_session_idle(journey.address, &session);
        } else {
            journey.wakes_at_once(&session, 3);
            assert_continued(&journey.request(3), &journey.request(1), "FINISHED");
        }
        assert_eq!(journey.reads(&session), (1, 0), "stopped: {stopped}");
        assert_eq!(journey.cost(&session).1, "catalog-api-subtotal");
        journey.finish();
    }
}

/// A transient budget reservation skip during a streaming answer must not
/// disable refreshes once the answer settles and its Session parks.
#[test]
fn a_transient_budget_skip_during_a_long_answer_still_refreshes_when_parked() {
    let _journey = process_journey_custody();
    // $0.141 a call; refresh ceiling is $0.66. While the second answer streams,
    // its worst-case reservation (~$1.92 output) leaves no room under $2.00 for
    // a refresh; once it settles ($0.282 spent), two parked reads fit and pay.
    let used = || usage(40_000, 70_000, 0);
    let (answer, finish) = long("It is running.", used());
    let scripts = vec![
        build(used()),
        answer,
        unheard(used()),
        unheard(used()),
        text("The build passed.", used()),
    ];
    let journey = refreshing_in_turn("cache-refresh-transient-budget", &for_an_hour, scripts);
    let arguments = ["--max-budget-usd", "2.00", "--prompt", "build"];
    let (ran, session) = journey.run(&arguments, |_| {
        polling::wait_calls(&journey.provider.calls, 2);
        journey.permit();
        thread::sleep(Duration::from_millis(300));
        assert_eq!(journey.calls(), 2);
        let _ = finish.wait();
        let session = journey.parked();
        journey.settles_at(4);
        journey.release();
        session
    });
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert!(ran.stdout.contains("The build passed."), "{}", ran.stdout);
    assert_eq!(journey.calls(), 5);
    assert_eq!(journey.reads(&session), (2, 2));
    journey.finish();
}

fn refresh_events(service: &Path, session: &str, kind: &str) -> Vec<serde_json::Value> {
    let db = rusqlite::Connection::open(service.join("database.sqlite3"))
        .unwrap_or_else(|e| panic!("db: {e}"));
    let mut stmt = db
        .prepare("SELECT data FROM event WHERE aggregate_id = ?1 AND type = ?2 ORDER BY seq")
        .unwrap_or_else(|e| panic!("stmt: {e}"));
    let rows = stmt
        .query_map([session, kind], |r| r.get::<_, String>(0))
        .unwrap_or_else(|e| panic!("{kind}: {e}"))
        .map(|raw| {
            serde_json::from_str(&raw.unwrap_or_else(|e| panic!("{e}")))
                .unwrap_or_else(|e| panic!("{e}"))
        })
        .collect();
    rows
}

/// An unpriced Anthropic model on a fresh offline profile (no models-dev-cache.json)
/// still refreshes via cautious ratios up to MAX_UNPRICED_REFRESHES (6), stops on
/// cache miss, records honest null ceilings with real usage, keeps estimatedCost
/// unavailable, and fails closed under `--max-budget-usd`.
#[test]
fn unpriced_anthropic_model_refreshes_with_cautious_ratios_and_honest_null_ceiling() {
    let _journey = process_journey_custody();
    const UNLISTED: &str = "claude-unlisted-99";
    let unlisted = |root: &Path| {
        offer(root, UNLISTED, None);
        assert!(!root.join("models-dev-cache.json").exists());
    };
    let mut scripts = vec![build(warm()), text("It is running.", warm())];
    scripts.extend((0..6).map(|_| unheard(warm())));
    scripts.push(text("It passed.", warm()));
    let journey = refreshing("cache-refresh-unlisted-cap", unlisted, scripts);
    let session = journey.park(UNLISTED);
    journey.settles_at(8);
    let parked = journey.request(2);
    for read in 3..=8 {
        assert_same_prompt(&journey.request(read), &parked);
    }
    journey.wakes_at_once(&session, 9);
    assert_undisturbed(&journey.request(9), &parked, "It is running.");
    assert_eq!(journey.reads(&session), (6, 6));

    let started = refresh_events(
        &journey.layout.service,
        &session,
        "session.cache.refresh.started.1",
    );
    assert_eq!(started.len(), 6);
    assert!(
        started.iter().all(|row| row["ceilingUsd"].is_null()),
        "{started:?}"
    );
    let ended = refresh_events(
        &journey.layout.service,
        &session,
        "session.cache.refresh.ended.1",
    );
    assert_eq!(ended.len(), 6);
    assert!(
        ended
            .iter()
            .all(|row| row["usage"]["usage"]["cacheReadInputTokens"]["count"] == 100_000),
        "{ended:?}"
    );

    let page = json(
        journey.address,
        "GET",
        &format!("/api/session/{session}/message?order=asc"),
        "",
    );
    let assistants: Vec<_> = page["data"]
        .as_array()
        .unwrap_or_else(|| panic!("rows: {page}"))
        .iter()
        .filter(|row| row["type"] == "assistant")
        .collect();
    assert_eq!(assistants.len(), 3);
    for row in assistants {
        assert_eq!(
            row["metadata"]["estimatedCost"],
            serde_json::json!({"status": "unavailable", "reason": "model-price-unavailable"}),
            "{row}"
        );
    }
    assert_eq!(journey.cost(&session).1, "unavailable");

    let (ran, ()) = journey.run_model(
        UNLISTED,
        &["--max-budget-usd", "1.00", "--prompt", "hi"],
        |_| {},
    );
    assert_ne!(ran.code, Some(0), "{}", ran.stdout);
    let combined = format!("{}{}", ran.stdout, ran.stderr);
    assert!(combined.contains("no catalog USD price"), "{combined}");
    assert_eq!(journey.calls(), 9);
    journey.finish();

    let miss_scripts = vec![
        build(warm()),
        text("It is running.", warm()),
        unheard(usage(0, 0, 100_000)),
        text("It passed.", warm()),
    ];
    let journey = refreshing("cache-refresh-unlisted-miss", unlisted, miss_scripts);
    let session = journey.park(UNLISTED);
    journey.settles_at(3);
    journey.wakes_at_once(&session, 4);
    assert_eq!(journey.reads(&session), (1, 1));
    journey.finish();
}

/// A model priced ONLY in `models-dev-cache.json` refreshes with its cached USD
/// rates, estimates `estimatedCost` with `imported-catalog-usd-per-million`,
/// computes `session_cost` as `catalog-api-estimate`, and enforces `--max-budget-usd`.
#[test]
fn model_priced_only_in_models_dev_cache_refreshes_estimates_and_enforces_budget() {
    let _journey = process_journey_custody();
    const CACHED_ONLY: &str = "claude-cached-only-5-6";
    let cached_profile = |root: &Path| {
        offer(root, CACHED_ONLY, None);
        let path = root.join("grapt.jsonc");
        let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("config: {e}"));
        let mut config: serde_json::Value =
            serde_json::from_str(&text).unwrap_or_else(|e| panic!("config: {e}"));
        config["prompt_cache_ttl"] = "1h".into();
        fs::write(&path, config.to_string()).unwrap_or_else(|e| panic!("config: {e}"));
        let body = serde_json::json!({
            "anthropic": {
                "id": "anthropic",
                "models": {
                    CACHED_ONLY: {
                        "id": CACHED_ONLY,
                        "limit": {"context": 200_000, "output": 16_384},
                        "cost": {"input": 4.0, "output": 20.0, "cache_read": 0.2, "cache_write": 5.0}
                    }
                }
            }
        });
        grapt_connections::catalog::refresh::Cached::fetched(
            &serde_json::to_vec(&body).unwrap_or_else(|e| panic!("encode: {e}")),
            None,
            1,
        )
        .unwrap_or_else(|e| panic!("cached: {e}"))
        .write(root)
        .unwrap_or_else(|e| panic!("write cache: {e}"));
    };
    // 20k fresh + 100k cached at $4/$0.2/$8(1h): $0.10006 per call, $0.78 saving -> 7 reads
    // (> MAX_UNPRICED_REFRESHES = 6, proving cached USD rates drove the payoff bound).
    let used = || usage(20_000, 100_000, 0);
    let mut scripts = vec![build(used()), text("It is running.", used())];
    scripts.extend((0..7).map(|_| unheard(used())));
    // After 9 calls ($0.90054), 300k fresh ($1.20006) pushes total past $2.00 budget.
    scripts.push(context_quality::anthropic_read(
        "toolu_read",
        "notes.txt",
        usage(300_000, 0, 0),
    ));
    scripts.push(text("must not run past the limit", used()));
    let journey = refreshing("cache-refresh-cached-only", cached_profile, scripts);
    fs::write(journey.layout.workspace.join("notes.txt"), "notes\n")
        .unwrap_or_else(|e| panic!("notes: {e}"));
    let arguments = ["--max-budget-usd", "2.00", "--prompt", "build"];
    let (ran, session) = journey.run_model(CACHED_ONLY, &arguments, |_| {
        let session = journey.parked();
        journey.settles_at(9);
        journey.release();
        session
    });
    assert_ne!(ran.code, Some(0), "{}", ran.stdout);
    let combined = format!("{}{}", ran.stdout, ran.stderr);
    assert!(combined.contains("USD budget reached"), "{combined}");
    assert_eq!(journey.calls(), 10);
    assert_eq!(journey.reads(&session), (7, 7));
    let started = refresh_events(
        &journey.layout.service,
        &session,
        "session.cache.refresh.started.1",
    );
    assert_eq!(started.len(), 7);
    assert!(
        started
            .iter()
            .all(|row| row["ceilingUsd"].as_f64().is_some_and(|v| v > 0.0)),
        "{started:?}"
    );

    // Verify `estimatedCost` uses `imported-catalog-usd-per-million`.
    let page = json(
        journey.address,
        "GET",
        &format!("/api/session/{session}/message?order=asc"),
        "",
    );
    let assistants: Vec<_> = page["data"]
        .as_array()
        .unwrap_or_else(|| panic!("rows: {page}"))
        .iter()
        .filter(|row| row["type"] == "assistant")
        .collect();
    assert_eq!(assistants.len(), 3);
    for row in &assistants {
        let est = &row["metadata"]["estimatedCost"];
        assert_eq!(est["status"], "estimated", "{row}");
        assert_eq!(est["policy"], "imported-catalog-usd-per-million", "{row}");
        assert!(est["usd"].as_f64().is_some_and(|v| v > 0.0), "{row}");
    }
    // Verify `session_cost` reports `catalog-api-estimate` matching all 10 calls.
    let (spent, status) = journey.cost(&session);
    assert_eq!(status, "catalog-api-estimate");
    let expected = 9.0 * 0.100_06 + 1.200_06;
    assert!((spent - expected).abs() < 1e-6, "{spent} vs {expected}");
    journey.finish();
}

/// A `max_tokens: 1` refresh reply whose thinking block closes without a replay
/// signature must not kill the refresh stream: the probe still records usage
/// and keeps refreshing the prompt.
#[test]
fn an_unsigned_thinking_refresh_reply_still_keeps_the_cache_alive() {
    let _journey = process_journey_custody();
    let unsigned_thinking = || {
        let frames = [
            serde_json::json!({"type":"message_start","message":{"id":"msg_ref","type":"message","role":"assistant","content":[],"model":SONNET,"stop_reason":null,"stop_sequence":null,"usage":warm()}}),
            serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"cut at 1"}}),
            serde_json::json!({"type":"content_block_stop","index":0}),
            serde_json::json!({"type":"message_delta","delta":{"stop_reason":"max_tokens","stop_sequence":null},"usage":{"output_tokens":1}}),
            serde_json::json!({"type":"message_stop"}),
        ];
        Script::Raw(
            frames
                .iter()
                .map(|frame| format!("data: {frame}\n\n"))
                .collect(),
        )
    };
    // 2 turn calls + 2 unsigned-thinking refreshes + woken answer.
    let scripts = vec![
        build(warm()),
        text("It is running.", warm()),
        unsigned_thinking(),
        unsigned_thinking(),
        text("It passed.", warm()),
    ];
    let journey = refreshing("cache-refresh-unsigned-thinking", sonnet, scripts);
    let session = journey.park(SONNET);
    polling::wait_calls(&journey.provider.calls, 4);
    journey.wakes_at_once(&session, 5);
    assert_undisturbed(&journey.request(5), &journey.request(2), "It is running.");
    assert_eq!(journey.reads(&session), (2, 2));
    journey.finish();
}
