//! Real-binary end-to-end test for `--bidi-stdio --jsonl`.
use std::io::{BufRead, BufReader, Write};
use std::{collections::BTreeMap, fs, process::Stdio, sync::mpsc, time::Duration};

use serde_json::{json, Value};

use super::provider_wire::{Endpoint, WireReply};
use super::{bounded, embedded_run, runtime, text, wire_profile, Scratch, TestResult, APP};

type Str = String;
type Turn = (Str, Option<bool>, Str, Str, Str, Option<(Str, Str)>);
type FrameRx = mpsc::Receiver<Result<Value, Str>>;

#[derive(serde::Deserialize)]
struct Fixture {
    replies: BTreeMap<Str, WireReply>,
    bad_frames: Vec<(Str, Str, Option<Str>)>,
    turns: Vec<Turn>,
}

fn wait(rx: &FrameRx, mut p: impl FnMut(&Value) -> bool) -> TestResult<Vec<Value>> {
    let end = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut seen = Vec::new();
    while let Some(rem) = end.checked_duration_since(tokio::time::Instant::now()) {
        let f = rx.recv_timeout(rem)?.map_err(std::io::Error::other)?;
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
    let script = ["turn1", "write1", "after_write", "write2"].map(|k| fx.replies[k].clone());
    let rt = runtime()?;
    let ep = rt.block_on(Endpoint::bind(script, fx.replies["turn2"].clone()))?;
    let s = Scratch::new()?;
    let dir = wire_profile(&s.0.join("profile"), &ep.base, None, true)?;
    let args = embedded_run(text(&dir)?, &["--bidi-stdio", "--jsonl", "--author"]);
    let mut cmd = s.command(APP.as_ref());
    cmd.current_dir(&dir).args(args);
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
    let mut stdin = child.stdin.take().ok_or("in")?;
    let stdout = child.stdout.take().ok_or("out")?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = BufReader::new(stdout).lines().try_for_each(|raw| {
            let r = raw
                .map_err(|e| e.to_string())
                .and_then(|l| serde_json::from_str(&l).map_err(|e| format!("non-JSON {l:?}: {e}")));
            tx.send(r).map_err(|_| ())
        });
    });
    let mut send = |m: &str| -> std::io::Result<()> { writeln!(stdin, "{m}") };
    let ready = wait(&rx, |f| f["type"] == "ready")?;
    assert_eq!(ready[0]["protocol"], "grapt.bidi.v1");
    for (raw, code, id) in &fx.bad_frames {
        send(raw)?;
        let e = wait(&rx, |f| f["type"] == "error")?.pop().ok_or("err")?;
        assert_eq!(e["code"], *code, "{e}");
        assert_eq!(e["id"].as_str(), id.as_deref(), "{e}");
    }
    for (prompt, approve, id, st, needle, check) in &fx.turns {
        if let Some((f, _)) = check {
            fs::write(dir.join(f), "old")?;
        }
        send(prompt)?;
        if let Some(allow) = approve {
            let mut perm = None;
            wait(&rx, |f| {
                let row = f["data"]
                    .as_array()
                    .and_then(|r| r.iter().find(|x| x["status"] == "pending"));
                perm = row.and_then(|r| r["id"].as_str()).map(str::to_owned);
                perm.is_some()
            })?;
            let p = perm.ok_or("perm")?;
            let msg = if *allow {
                json!({"type": "permission", "id": id, "request_id": p, "decision": "once"})
            } else {
                json!({"type": "interrupt", "id": id})
            };
            send(&msg.to_string())?;
        }
        let fs = wait(&rx, |f| f["type"] == "turn_complete")?;
        let ok = fs.iter().any(|f| f["type"] == "ack" && f["id"] == *id)
            && fs.iter().any(|f| f.to_string().contains(needle));
        assert!(ok, "{id}/{needle}: {fs:?}");
        assert_eq!(fs.last().map(|f| &f["status"]), Some(&json!(st)), "{fs:?}");
        if let Some((f, w)) = check {
            assert_eq!(fs::read_to_string(dir.join(f))?, *w);
        }
    }
    send(r#"{"type":"close","id":"c1"}"#)?;
    let c = wait(&rx, |f| f["type"] == "ack" && f["id"] == "c1")?;
    let cmd = c.last().map(|f| &f["command"]);
    assert_eq!(cmd, Some(&json!("close")), "{c:?}");
    drop(stdin);
    assert!(bounded(child)?.success(), "bidi child failed");
    let req = ep.requests.try_iter().nth(1).ok_or("second")?.1.to_string();
    let has = req.contains("remember alpha") && req.contains("turn-one-reply");
    assert!(has, "{req}");
    Ok(())
}
