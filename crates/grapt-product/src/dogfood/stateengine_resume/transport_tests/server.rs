//! The scripted StateEngine server the transport tests resume against.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use grapt_types::SessionId;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::dogfood::stateengine_resume::SessionCapabilities;

/// How one connection's server answers.
pub(super) struct Script {
    pub(super) calls: Arc<AtomicUsize>,
    pub(super) mode: String,
    /// How long the first call stalls before it answers.
    pub(super) resume_delay: Duration,
    /// A door notice the first answer carries.
    pub(super) shout: Option<String>,
    /// A capability replaced while the first call is in flight.
    pub(super) rebind: Option<(Arc<Mutex<SessionCapabilities>>, SessionId)>,
}

pub(super) async fn serve(stream: tokio::net::TcpStream, script: Script) -> Result<(), String> {
    let (read, mut write) = tokio::io::split(stream);
    let mut read = BufReader::new(read);
    let calls = if script.mode == "rust-cache" { 56 } else { 12 };
    for _ in 0..calls {
        let mut line = String::new();
        let count = tokio::io::AsyncReadExt::take(&mut read, 8192)
            .read_line(&mut line)
            .await
            .map_err(|e| e.to_string())?;
        if count == 0 {
            return Ok(());
        }
        let request: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
        let result = match request["method"].as_str() {
            Some("initialize") => {
                json!({"protocolVersion":grapt_mcp::PROTOCOL_VERSION,"capabilities":{"tools":{}},"serverInfo":{"name":"stateengine","version":"fixture-2"}})
            }
            Some("notifications/initialized") => continue,
            Some("tools/list") => script.tools(),
            Some("tools/call") => script.call(&request["params"]).await?,
            _ => return Err("unexpected fixture method".into()),
        };
        write
            .write_all(
                (json!({"jsonrpc":"2.0","id":request["id"],"result":result}).to_string() + "\n")
                    .as_bytes(),
            )
            .await
            .map_err(|e| e.to_string())?;
    }
    Err("fixture call bound reached".into())
}

impl Script {
    fn rust(&self) -> bool {
        self.mode.starts_with("rust-")
    }

    fn tools(&self) -> Value {
        if self.rust() {
            return json!({"tools":[{
                "name":"stateengine_resume","inputSchema":{
                    "$defs":{"Cursor":{"type":"string","minLength":1,"maxLength":4096}},
                    "type":"object","properties":{
                        "since":{"anyOf":[{"$ref":"#/$defs/Cursor"},{"type":"null"}],"default":null},
                        "byte_budget":{"type":"integer"}}}
            }]});
        }
        json!({"tools":[
            {"name":"stateengine_resume","inputSchema":{"type":"object","properties":{"since":{"type":"string"},"byte_budget":{"type":"integer"}}}},
            {"name":"stateengine_msg_list","inputSchema":{"type":"object"}}
        ]})
    }

    async fn call(&self, params: &Value) -> Result<Value, String> {
        let ordinal = self.calls.fetch_add(1, Ordering::SeqCst);
        if ordinal == 0 {
            tokio::time::sleep(self.resume_delay).await;
            if let Some((custody, session)) = &self.rebind {
                custody
                    .lock()
                    .map_err(|_| "custody")?
                    .put(session.clone(), "SCC_CAPABILITY")?;
            }
        }
        assert_eq!(
            params["_meta"]["stateengine.session-capability-v1"],
            "SCC_CAPABILITY"
        );
        assert!(params["arguments"].get("agent_id").is_none());
        let body = if self.rust() {
            assert_eq!(params["name"], "stateengine_resume");
            if self.mode == "rust-cache" {
                assert!(
                    params["arguments"].get("since").is_none()
                        && params["arguments"].get("packet_id").is_none(),
                    "expected a packetless cold resume"
                );
            } else if ordinal == 0 {
                assert!(params["arguments"].get("since").is_none());
            } else {
                assert_eq!(params["arguments"]["since"], rust_cursor(&self.mode, 0));
            }
            let mut reply = rust_reply(&self.mode, ordinal);
            if self.mode == "rust-cache" && ordinal == 50 {
                reply["principal"]["session_id"] = json!("ses_other_remote");
            }
            reply
        } else if ordinal == 1 && self.mode != "wrong" {
            assert_eq!(params["name"], "stateengine_msg_list");
            assert_eq!(
                params["arguments"],
                json!({"unread_only":true,"select":"newest","limit":20})
            );
            json!({"complete":true,"messages":[{"body":"finish the admitted fixture task"}]})
        } else {
            self.resume(params, ordinal)
        };
        let mut result = json!({"content":[{"type":"text","text":body.to_string()}]});
        if self.mode == "rust-error" {
            result["isError"] = json!(true);
        }
        if ordinal == 0 {
            if let Some(shout) = &self.shout {
                result["content"]
                    .as_array_mut()
                    .ok_or("fixture content array")?
                    .push(json!({"type":"text","text":shout}));
            }
        }
        Ok(result)
    }

    /// A schema-v2 resume answer: the first needs one inbox read, each later
    /// one is ready, and each call's cursor follows the one before it.
    fn resume(&self, params: &Value, ordinal: usize) -> Value {
        let wrong = self.mode == "wrong";
        assert_eq!(params["name"], "stateengine_resume");
        if ordinal == 0 || ordinal == 4 {
            assert!(params["arguments"].get("since").is_none());
        }
        if ordinal == 2 {
            assert_eq!(params["arguments"]["since"], "SCC_CURSOR_0");
        }
        if ordinal == 3 {
            assert_eq!(params["arguments"]["since"], "SCC_CURSOR_2");
        }
        let pending = ordinal == 0 && !wrong;
        let mut body = json!({"schema_version":2,"principal":{"project_id":"fixture","agent_id":if wrong {"agt_foreign"} else {"agt_fixture"},"verified":true,"identity_fingerprint":"fixture-fingerprint"},
            "resume_status":if pending {"needs_read"} else {"ready"},"complete":self.mode != "incomplete",
            "cursor":format!("SCC_CURSOR_{ordinal}"),
            "required_reads":if pending {vec![json!({"tool":"stateengine_msg_list","arguments":{"unread_only":true,"select":"newest","limit":20}})]} else {vec![]},
            "attention":{"status":"has_admitted_work","task":"continue fixture coding", "previous_private_handle":if ordinal == 2 {"SCC_CURSOR_0"} else {"none"}}});
        if self.mode == "v2-omitted-reads" && !pending {
            if let Some(object) = body.as_object_mut() {
                object.remove("required_reads");
            }
        }
        body
    }
}

fn rust_cursor(mode: &str, ordinal: usize) -> String {
    if mode == "rust-position" && ordinal == 0 {
        format!("Exact.Position~{}", "x".repeat(1400))
    } else {
        format!("SCC_CURSOR_{ordinal}")
    }
}

pub(super) fn rust_reply(mode: &str, ordinal: usize) -> Value {
    let mut reply = json!({
        "schema":"se.resume/v1","schema_version":1,
        "principal":{"project":{"id":"fixture","name":"fixture project"},
            "agent":{"id":"agt_fixture","name":"fixture agent"},"preview":false,
            "session_id":if mode == "rust-principal-change" && ordinal > 0 {
                "ses_other_remote"
            } else {"ses_remote"}},
        "cursor":rust_cursor(mode, ordinal),"since":null,
        "resume_status":"ready","complete":false,
        "code_status":{"state":"Unreadable","complete":false},
        "working_state":{"state":"absent"},"last_compaction":{"state":"absent"},
        "transcript_events":{"state":"present","value":[]},
        "required_reads":[],"omissions":[],
        "unread":{"items":[],"window":{"complete":true,"omitted":{"count":0,"reason":null}}}
    });
    if mode == "rust-needs-read" {
        reply["resume_status"] = json!("needs_read");
        reply["required_reads"] = json!([{
            "kind":"message","id":"msg_required","why":"read the complete authenticated message"
        }]);
        reply["omissions"] = json!([
            {"section":"recent_turns","reason":"byte budget","tool":"stateengine_event_read",
                "command":"","argv":[]},
            {"section":"working_state","reason":"byte budget","tool":"stateengine_working_state_get",
                "command":"","argv":[]},
            {"section":"recovery_commands","reason":"byte budget; expand resume for commands",
                "tool":"stateengine_resume","command":"se resume --budget 1048576",
                "argv":["se","resume","--budget","1048576"]}
        ]);
    } else if mode == "rust-integrity-blocked" {
        reply["resume_status"] = json!("integrity_blocked");
    } else if mode == "rust-unreadable" {
        reply["transcript_events"] = json!({"state":"unreadable"});
    } else if mode == "rust-wrong-project" {
        reply["principal"]["project"]["id"] = json!("foreign");
    } else if mode == "rust-wrong-agent" {
        reply["principal"]["agent"]["id"] = json!("agt_foreign");
    } else if mode == "rust-preview" {
        reply["principal"]["preview"] = json!(true);
    } else if mode == "rust-missing-session" {
        if let Some(principal) = reply["principal"].as_object_mut() {
            principal.remove("session_id");
        }
    } else if mode == "rust-null-session" {
        reply["principal"]["session_id"] = Value::Null;
    } else if mode == "rust-false-ready" {
        if let Some(reply) = reply.as_object_mut() {
            reply.remove("code_status");
        }
    } else if mode == "rust-unreadable-message" {
        reply["resume_status"] = json!("needs_read");
        reply["required_reads"] =
            json!([{"kind":"message","id":"msg_required","why":"read the complete message"}]);
        reply["unread"]["items"] =
            json!([{"id":"msg_required","unreadable":{"reason":"corrupt source"}}]);
    }
    reply
}
