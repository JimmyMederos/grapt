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
    let body = exercise("run", "run", &flags, &script)?[1].to_string();
    let has = body.contains("remember alpha") && body.contains("turn-one-reply");
    assert!(has, "{body}");
    Ok(())
}

#[test]
fn acp_declines_user_input_and_accepts_the_next_prompt() -> TestResult {
    let requests = exercise("acp", "acp", &[], &["question", "turn1"])?;
    assert_eq!(requests.len(), 3);
    let input = requests[1]["input"].as_array().ok_or("continuation")?;
    let ours = |i: &&Value| i["type"] == "function_call_output" && i["call_id"] == "call_question";
    let output = input.iter().find(ours).ok_or("question result")?;
    let result: Value = serde_json::from_str(output["output"].as_str().ok_or("output")?)?;
    assert_eq!(result["status"], "declined", "{result}");
    Ok(())
}

/// It refuses what it does not hold or offer. The client above never asked.
#[test]
fn acp_opens_its_door_to_a_client_that_asked() -> TestResult {
    exercise("acp profile", "door", &[], &["turn1"]).map(drop)
}

/// Each command left running ends once the prompt that started it was answered.
/// The first turn it wakes edits with approval; the second is cancelled. Only a
/// client that asked is told as each command, and each of the turns, is over;
/// its first prompt waits until the end of a helper was told.
#[cfg(unix)]
#[test]
fn acp_shows_approves_and_cancels_the_turns_its_session_was_woken_for() -> TestResult {
    let first = ["first", "turn1", "edit1", "after_write"];
    let all = [first, ["second", "turn1", "edit2", "turn2"]].concat();
    assert_eq!(exercise("acp home", "acp", &[], &all)?.len(), all.len());
    let all = [&["spawn", "turn2", "turn2"], &all[..]].concat();
    assert_eq!(exercise("acp home", "asks", &[], &all)?.len(), all.len());
    Ok(())
}

/// `case` names its fixture: the command, and its workspace when that is not
/// the profile, where no sandboxed command runs. `client` names how it opens.
/// What the fixture says it is told comes in that order, each frame once, among
/// all up to the end of the output, and with no other background notice.
fn exercise(case: &str, client: &str, flags: &[&str], script: &[&str]) -> TestResult<Vec<Value>> {
    let mut fx: Value = serde_json::from_str(include_str!("bidi_replies.json"))?;
    let replies: BTreeMap<String, WireReply> = serde_json::from_value(fx["replies"].take())?;

    let (rt, s) = (runtime()?, Scratch::new()?);
    let model = script.iter().map(|k| replies[*k].clone());
    let ep = rt.block_on(Endpoint::bind(model, replies["turn2"].clone()))?;
    let service = wire_profile(&s.0.join("profile"), &ep.base, None, true)?;
    let mut steps: Vec<Step> = serde_json::from_value(fx["opens"][client].take())?;
    steps.extend(serde_json::from_value::<Vec<Step>>(fx[case].take())?);
    let told: Vec<Fields> = serde_json::from_value(fx["told"][client][case].take())?;
    let (verb, dir) = case.split_once(' ').unwrap_or((case, "profile"));
    let (mut cmd, dir) = (s.command(APP.as_ref()), s.0.join(dir));
    let args = embedded(verb, text(&service)?, flags);
    cmd.current_dir(&dir).args(args).stdin(Stdio::piped());
    let mut child = cmd.stdout(Stdio::piped()).spawn()?;
    let mut stdin = child.stdin.take().ok_or("stdin")?;
    let stdout = BufReader::new(child.stdout.take().ok_or("stdout")?);
    let mut lines = stdout.lines().map(|l| Ok(serde_json::from_str(&l?)?));
    let (tx, rx) = mpsc::sync_channel(64);
    std::thread::spawn(move || lines.try_for_each(|line| tx.send(line)));
    // The first dynamic value is the workspace. Later steps reuse the session or permission ID.
    let mut captured = Value::from(text(&dir)?);
    // Null expectations require an absent field, such as an error on a successful reply.
    let matches = |f: &Value, all: &Fields| all.iter().all(|(p, v)| f.pointer(p) == v.as_ref());
    let touch = |f| fs::write(dir.join::<String>(f), "old");
    let mut frames: Vec<Value> = Vec::new();
    for step in steps {
        let mut send = step.send;
        step.touch.map(touch).transpose()?;
        if let Some(path) = step.insert {
            *send.pointer_mut(&path).ok_or("missing request field")? = captured.clone();
        }
        if !send.is_null() {
            let raw = send.to_string();
            writeln!(stdin, "{}", send.as_str().unwrap_or(&raw))?;
        }
        let (end, start) = (Instant::now() + Duration::from_secs(30), frames.len());
        while frames.len() == start || !matches(&frames[frames.len() - 1], &step.until) {
            frames.push(rx.recv_timeout(end - Instant::now())??);
        }
        let (reply, before) = frames[start..].split_last().ok_or("reply")?;
        assert!(matches(reply, &step.expect), "{reply}");
        if let Some(path) = step.capture {
            let value = reply.pointer(&path).and_then(Value::as_str);
            captured = value.ok_or("missing ID")?.into();
        }
        if let Some(fields) = step.seen {
            assert!(before.iter().any(|f| matches(f, &fields)), "{before:?}");
        }
        if let Some(needle) = step.contains {
            let found = before.iter().any(|f| f.to_string().contains(&needle));
            assert!(found, "{needle}: {before:?}");
        }
        if let Some((name, content)) = step.file {
            assert_eq!(fs::read_to_string(dir.join(name))?, content);
        }
    }
    drop(stdin);
    assert!(bounded(child)?.success(), "{verb} child failed");
    frames.extend(rx.iter().collect::<std::io::Result<Vec<_>>>()?);
    let notice = |f: &Value| f.to_string().contains(r#""method":"_grapt/"#);
    frames.retain(|f| notice(f) || told.iter().any(|all| matches(f, all)));
    let same = frames.iter().zip(&told).all(|(f, all)| matches(f, all));
    assert!(same && frames.len() == told.len(), "{frames:?}");
    Ok(ep.requests.try_iter().map(|(_, body)| body).collect())
}
