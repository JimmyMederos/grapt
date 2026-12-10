//! Real-binary end-to-end test for `--bidi-stdio --jsonl`.
use std::io::{BufRead, BufReader, Write};
use std::{collections::BTreeMap, fs, process::Stdio, sync::mpsc, time::Duration};

use serde_json::{json, Value};

use super::provider_wire::{Endpoint, WireReply};
use super::{bounded, embedded_run, runtime, text, wire_profile, Scratch, TestResult, APP};

#[derive(serde::Deserialize)]
struct Fixture {
    replies: BTreeMap<String, WireReply>,
    bad_frames: Vec<(String, String, Option<String>)>,
}

fn wait(rx: &mpsc::Receiver<Value>, mut p: impl FnMut(&Value) -> bool) -> TestResult<Vec<Value>> {
    let end = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut seen = Vec::new();
    while let Some(rem) = end.checked_duration_since(tokio::time::Instant::now()) {
        let f = rx.recv_timeout(rem)?;
        let hit = p(&f);
        seen.push(f);
        if hit {
            return Ok(seen);
        }
    }
    Err(format!("timeout: {seen:?}").into())
}

#[test]
fn bidi_stdio_multi_turn_permission_interrupt_and_close() -> TestResult {
    let fx: Fixture = serde_json::from_str(include_str!("bidi_replies.json"))?;
    let rt = runtime()?;
    let script = ["turn1", "write1", "after_write", "write2"].map(|k| fx.replies[k].clone());
    let ep = rt.block_on(Endpoint::bind(script, fx.replies["turn2"].clone()))?;
    let s = Scratch::new()?;
    let dir = wire_profile(&s.0.join("profile"), &ep.base, None, true)?;
    for f in ["approved.txt", "aborted.txt"] {
        fs::write(dir.join(f), "old")?;
    }
    let args = embedded_run(text(&dir)?, &["--bidi-stdio", "--jsonl", "--author"]);
    let mut cmd = s.command(APP.as_ref());
    cmd.current_dir(&dir).args(args).stdin(Stdio::piped());
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("stdin")?;
    let stdout = child.stdout.take().ok_or("stdout")?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if serde_json::from_str(&line).is_ok_and(|v| tx.send(v).is_err()) {
                break;
            }
        }
    });
    let mut send = |msg: &str| -> TestResult {
        writeln!(stdin, "{msg}")?;
        Ok(stdin.flush()?)
    };
    let pending = |f: &Value| {
        let rows = f["data"].as_array()?;
        rows.iter().find(|r| r["status"] == "pending")?["id"]
            .as_str()
            .map(str::to_owned)
    };
    let check = |id: &str, status: &str, needle: &str| -> TestResult {
        let fs = wait(&rx, |f| f["type"] == "turn_complete")?;
        assert!(fs.iter().any(|f| f["type"] == "ack" && f["id"] == id));
        assert!(fs.iter().any(|f| f.to_string().contains(needle)));
        assert_eq!(fs.last().map(|f| &f["status"]), Some(&json!(status)));
        Ok(())
    };

    let ready = wait(&rx, |f| f["type"] == "ready")?;
    assert_eq!(ready[0]["protocol"], "grapt.bidi.v1");
    send(r#"{"type":"prompt","id":"p1","text":"remember alpha"}"#)?;
    check("p1", "completed", "turn-one-reply")?;
    for (raw, code, id) in &fx.bad_frames {
        send(raw)?;
        let e = wait(&rx, |f| f["type"] == "error")?;
        let last = e.last().ok_or("err")?;
        assert_eq!(last["code"], *code);
        assert_eq!(last["id"].as_str(), id.as_deref());
    }
    send(r#"{"type":"prompt","id":"p2","text":"write approved"}"#)?;
    let mut perm = None;
    wait(&rx, |f| {
        perm = pending(f);
        perm.is_some()
    })?;
    let reply =
        json!({"type":"permission","id":"k1","request_id":perm.ok_or("perm")?,"decision":"once"});
    send(&reply.to_string())?;
    check("k1", "completed", "write-done")?;
    assert_eq!(fs::read_to_string(dir.join("approved.txt"))?, "ok");
    send(r#"{"type":"prompt","id":"p3","text":"write aborted"}"#)?;
    wait(&rx, |f| pending(f).is_some())?;
    send(r#"{"type":"interrupt","id":"i1"}"#)?;
    check("i1", "interrupted", "")?;
    assert_eq!(fs::read_to_string(dir.join("aborted.txt"))?, "old");
    send(r#"{"type":"close","id":"c1"}"#)?;
    let closed = wait(&rx, |f| f["type"] == "ack" && f["id"] == "c1")?;
    assert_eq!(closed.last().map(|f| &f["command"]), Some(&json!("close")));
    drop(stdin);
    assert!(bounded(child)?.success());
    let reqs: Vec<_> = ep.requests.try_iter().collect();
    let second = reqs.get(1).ok_or("second")?.1.to_string();
    assert!(second.contains("remember alpha") && second.contains("turn-one-reply"));
    Ok(())
}
