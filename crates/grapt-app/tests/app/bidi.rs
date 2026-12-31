//! Both stdio protocols over a real service and loopback model.
use super::provider_wire::{Endpoint, WireReply};
use super::{bounded, embedded, runtime, text, wire_profile, Scratch, TestResult, APP};
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::{collections::BTreeMap, fs, process::Stdio, sync::mpsc, time::Duration};
use tokio::time::Instant;

type Fields = BTreeMap<String, Option<Value>>;

/// JSON pointers select the terminal frame (until), its required fields (expect),
/// and a required intermediate frame (seen).
#[derive(serde::Deserialize)]
struct Step {
    send: Value,
    capture: Option<String>,
    insert: Option<String>,
    until: Fields,
    expect: Fields,
    seen: Option<Fields>,
    contains: Option<String>,
    file: Option<(String, String)>,
    touch: Option<String>,
}

#[test]
fn bidi_stdio_multi_turn_permission_interrupt_and_close() -> TestResult {
    let flags = ["--bidi-stdio", "--jsonl", "--author"];
    let script = ["turn1", "write1", "after_write", "write2"];
    let body = exercise("run", &flags, &script)?[1].to_string();
    let has = body.contains("remember alpha") && body.contains("turn-one-reply");
    assert!(has, "{body}");
    Ok(())
}

#[test]
fn acp_declines_user_input_and_accepts_the_next_prompt() -> TestResult {
    let requests = exercise("acp", &[], &["question", "turn1"])?;
    assert_eq!(requests.len(), 3);
    let input = requests[1]["input"].as_array().ok_or("continuation")?;
    let output = input
        .iter()
        .find(|i| i["type"] == "function_call_output" && i["call_id"] == "call_question")
        .ok_or("question result")?;
    let result: Value = serde_json::from_str(output["output"].as_str().ok_or("output")?)?;
    assert_eq!(result["status"], "declined", "{result}");
    Ok(())
}

/// Each command left running ends once the prompt that started it was answered.
/// The first turn it wakes edits with approval; the second is cancelled. Then
/// a helper ends, during the prompt that started it or after. The client asked
/// to be told as each of them, and each woken turn, is over.
#[cfg(unix)]
#[test]
fn acp_shows_approves_and_cancels_the_turns_its_session_was_woken_for() -> TestResult {
    let first = ["first", "turn1", "edit1", "after_write", "second"];
    let script = [first, ["turn1", "edit2", "turn2", "spawn", "turn2"]].concat();
    assert!(exercise("acp home", &[], &script)?.len() >= script.len());
    Ok(())
}

/// `case` names its fixture: the command, and its workspace when that is not
/// the profile, where no sandboxed command runs.
fn exercise(case: &str, flags: &[&str], script: &[&str]) -> TestResult<Vec<Value>> {
    let mut fx: Value = serde_json::from_str(include_str!("bidi_replies.json"))?;
    let replies: BTreeMap<String, WireReply> = serde_json::from_value(fx["replies"].take())?;

    let (rt, s) = (runtime()?, Scratch::new()?);
    let model = script.iter().map(|k| replies[*k].clone());
    let ep = rt.block_on(Endpoint::bind(model, replies["turn2"].clone()))?;
    let service = wire_profile(&s.0.join("profile"), &ep.base, None, true)?;
    let steps: Vec<Step> = serde_json::from_value(fx[case].take())?;
    let (verb, dir) = case.split_once(' ').unwrap_or((case, "profile"));
    let (mut cmd, dir) = (s.command(APP.as_ref()), s.0.join(dir));
    let args = embedded(verb, text(&service)?, flags);
    cmd.current_dir(&dir).args(args).stdin(Stdio::piped());
    let mut child = cmd.stdout(Stdio::piped()).spawn()?;
    let mut stdin = child.stdin.take().ok_or("stdin")?;
    let mut lines = BufReader::new(child.stdout.take().ok_or("stdout")?).lines();
    let (tx, rx) = mpsc::sync_channel(64);
    std::thread::spawn(move || lines.try_for_each(|line| tx.send(line)));
    // The first dynamic value is the workspace. Later steps reuse the session or permission ID.
    let mut captured = Value::from(text(&dir)?);
    for (name, _) in steps.iter().filter_map(|s| s.file.as_ref()) {
        fs::write(dir.join(name), "old")?;
    }
    for step in steps {
        let mut send = step.send;
        step.touch.map(|f| fs::write(dir.join(f), "")).transpose()?;
        if let Some(path) = step.insert {
            *send.pointer_mut(&path).ok_or("missing request field")? = captured.clone();
        }
        if !send.is_null() {
            let raw = send.to_string();
            writeln!(stdin, "{}", send.as_str().unwrap_or(&raw))?;
        }
        let end = Instant::now() + Duration::from_secs(30);
        let mut frames = Vec::new();
        // Null expectations require an absent field, such as an error on a successful reply.
        let matches =
            |f: &Value, fields: &Fields| fields.iter().all(|(p, v)| f.pointer(p) == v.as_ref());
        let reply = loop {
            let left = end.checked_duration_since(Instant::now());
            let f: Value = serde_json::from_str(&rx.recv_timeout(left.ok_or("timeout")?)??)?;
            if matches(&f, &step.until) {
                break f;
            }
            frames.push(f);
        };
        assert!(matches(&reply, &step.expect), "{reply}");
        if let Some(path) = step.capture {
            let value = reply.pointer(&path).ok_or("missing ID")?;
            captured = value.as_str().ok_or("invalid ID")?.into();
        }
        if let Some(fields) = step.seen {
            assert!(frames.iter().any(|f| matches(f, &fields)), "{frames:?}");
        }
        if let Some(needle) = step.contains {
            let found = frames.iter().any(|f| f.to_string().contains(&needle));
            assert!(found, "{needle}: {frames:?}");
        }
        if let Some((name, content)) = step.file {
            assert_eq!(fs::read_to_string(dir.join(name))?, content);
        }
    }
    drop(stdin);
    assert!(bounded(child)?.success(), "{verb} child failed");
    Ok(ep.requests.try_iter().map(|(_, body)| body).collect())
}
