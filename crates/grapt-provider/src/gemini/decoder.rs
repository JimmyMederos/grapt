//! GenerateContent SSE chunks, with bounded signed-part replay.
// Copyright 2023 Vercel, Inc. SPDX-License-Identifier: Apache-2.0
// Adapted from vercel/ai packages/google/src/google-language-model.ts at
// 7772d0ca0f7abc2cb2a0ad61b0272a72655d780d. Modified: shared sink and sealed replay.
use crate::decode_sink::DecodeSink;
use crate::replay::ReplayBinding;
use crate::{FinishReason, ProviderFailureClass as Failure, TokenUsage, ToolExecution};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) struct Decoder {
    binding: ReplayBinding,
    attempt: String,
    names: std::collections::BTreeMap<String, String>,
    calls: BTreeSet<String>,
    text: Option<Value>,
    finish: Option<FinishReason>,
    usage: Option<TokenUsage>,
    peak_thoughts: u64,
}
impl std::fmt::Debug for Decoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeminiDecoder").finish_non_exhaustive()
    }
}
impl Decoder {
    pub(crate) fn new(
        binding: ReplayBinding,
        attempt: String,
        tools: &[crate::ToolDefinition],
    ) -> Self {
        Self {
            binding,
            attempt,
            names: tools
                .iter()
                .map(|tool| (super::wire_name(&tool.name), tool.name.clone()))
                .collect(),
            calls: BTreeSet::new(),
            text: None,
            finish: None,
            usage: None,
            peak_thoughts: 0,
        }
    }
    pub(crate) fn decode(&mut self, payload: &str, sink: &mut DecodeSink<'_>) {
        let arguments = match scan_function_call_args(payload) {
            Ok(arguments) => arguments,
            Err(reason) => {
                sink.fail(Failure::InvalidProviderOutput, reason);
                return;
            }
        };
        let value: Value = match serde_json::from_str(payload) {
            Ok(value) => value,
            Err(_) => {
                sink.fail(
                    Failure::InvalidProviderOutput,
                    "Gemini sent an invalid JSON frame",
                );
                return;
            }
        };
        if let Some(error) = present(&value, "error") {
            fail_frame(error, sink);
            return;
        }
        self.observe_usage(&value, sink);
        if present(&value["promptFeedback"], "blockReason")
            .and_then(Value::as_str)
            .is_some_and(|reason| reason != "BLOCK_REASON_UNSPECIFIED")
        {
            sink.terminal(FinishReason::ContentFilter, self.usage.take());
            return;
        }
        let Some(candidates) = value.get("candidates").and_then(Value::as_array) else {
            let known_empty = value.get("candidates").is_some_and(Value::is_null)
                || value.get("promptFeedback").is_some();
            if !known_empty && value.get("usageMetadata").is_none() {
                sink.fail(
                    Failure::InvalidProviderOutput,
                    "Gemini frame has no candidates or usage",
                );
            }
            return;
        };
        if candidates.len() > 1
            || candidates.first().is_some_and(|candidate| {
                candidate["index"].as_u64().is_some_and(|index| index != 0)
            })
        {
            sink.fail(
                Failure::InvalidProviderOutput,
                "Gemini returned an unexpected candidate",
            );
            return;
        }
        let Some(candidate) = candidates.first() else {
            return;
        };
        sink.generation_started();
        if let Err(reason) = self.candidate_parts(candidate, &arguments, sink) {
            sink.fail(Failure::InvalidProviderOutput, reason);
            return;
        }
        if let Some(reason) = present(candidate, "finishReason") {
            let Some(reason) = reason.as_str() else {
                sink.fail(
                    Failure::InvalidProviderOutput,
                    "Gemini finish reason is invalid",
                );
                return;
            };
            if reason == "FINISH_REASON_UNSPECIFIED" {
                return;
            }
            if let Err(reason) = self.close_text(sink) {
                sink.fail(Failure::InvalidProviderOutput, reason);
                return;
            }
            self.finish = Some(match reason {
                "STOP" if !self.calls.is_empty() => FinishReason::ToolCalls,
                "STOP" => FinishReason::Stop,
                "MAX_TOKENS" => FinishReason::Length,
                "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII"
                | "IMAGE_SAFETY" => FinishReason::ContentFilter,
                "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" => {
                    sink.fail(
                        Failure::InvalidProviderOutput,
                        "Gemini refused its generated function call",
                    );
                    return;
                }
                _ => FinishReason::Unknown,
            });
        }
    }
    /// Keep the usage a frame reports. Until the finish, the frame itself shows
    /// the stream alive, and a growing count is all that shows thoughts the
    /// request did not ask to see.
    fn observe_usage(&mut self, frame: &Value, sink: &mut DecodeSink<'_>) {
        if self.finish.is_none() {
            sink.alive();
        }
        match crate::usage::gemini::normalize(frame) {
            Ok(Some(usage)) => {
                let count = usage.reasoning().value().unwrap_or(0);
                if self.finish.is_none() && count > self.peak_thoughts {
                    self.peak_thoughts = count;
                    sink.working();
                }
                sink.remember_usage(usage.clone());
                self.usage = Some(usage);
            }
            Ok(None) => (),
            Err(error) => sink.invalid_usage(error),
        }
    }

    fn candidate_parts(
        &mut self,
        candidate: &Value,
        arguments: &BTreeMap<usize, &str>,
        sink: &mut DecodeSink<'_>,
    ) -> Result<(), &'static str> {
        if let Some(parts) = present(&candidate["content"], "parts") {
            let parts = parts
                .as_array()
                .filter(|parts| parts.len() <= 1024)
                .ok_or("Gemini parts exceed their shape bound")?;
            if self.finish.is_some() && !parts.is_empty() {
                return Err("Gemini output followed its finish");
            }
            let mut first = true;
            for (index, part) in parts.iter().enumerate().filter(|(_, part)| !part.is_null()) {
                // Null parts still count toward the raw wire index.
                if !first {
                    self.close_text(sink)?;
                }
                first = false;
                self.part(part, arguments.get(&index).copied(), sink)?;
            }
        }
        Ok(())
    }

    fn part(
        &mut self,
        raw: &Value,
        arguments: Option<&str>,
        sink: &mut DecodeSink<'_>,
    ) -> Result<(), &'static str> {
        if let Some(call) = present(raw, "functionCall") {
            if !call.is_object() {
                return Err("Gemini function call is not an object");
            }
            // Value is suitable for replay validation, but may round a decimal
            // before the builtin integer check sees its fractional digits.
            let arguments = if present(call, "args").is_some() {
                arguments.ok_or("Gemini function call arguments are missing from the frame")?
            } else {
                "{}"
            };
            self.close_text(sink)?;
            let id = match present(call, "id") {
                Some(value) => value
                    .as_str()
                    .filter(|id| !id.is_empty() && id.len() <= 256)
                    .ok_or("Gemini call identity is malformed")?
                    .to_owned(),
                None => format!("gemini-{}-{}", self.attempt, self.calls.len()),
            };
            if !self.calls.insert(id.clone()) {
                return Err("Gemini repeated a function call identity");
            }
            let mut part = json!({"functionCall": {
                "id": id,
                "name": call["name"],
                "args": present(call, "args").cloned().unwrap_or_else(|| json!({})),
            }});
            if let Some(signature) = present(raw, "thoughtSignature") {
                part["thoughtSignature"] = signature.clone();
            }
            let part = crate::replay::gemini::part(&part)?;
            let state = crate::replay::gemini::state(&part, &self.binding)?;
            let call = &part["functionCall"];
            let raw_name = call["name"].as_str().ok_or("Gemini call name is missing")?;
            // Reverse-map offered wire names; pass other unoffered names through
            // only when `wire_name` preserves them verbatim so ToolLens Tier 2
            // recovery works without poisoning replay or bypassing hashed tools.
            let name = match self.names.get(raw_name) {
                Some(offered) => offered.as_str(),
                None if super::wire_name(raw_name) == raw_name => raw_name,
                None => return Err("Gemini called an invalid function name"),
            };
            let id = grapt_types::ToolCallId::new(id).ok_or("Gemini call identity is invalid")?;
            let key = id.as_str().to_owned();
            sink.tool_input_opened(&key, id, name, ToolExecution::Local);
            sink.tool_input_delta(&key, arguments);
            sink.tool_input_closed_with_state(&key, state);
            return Ok(());
        }
        let mut raw = raw.clone();
        if let Some(fields) = raw.as_object_mut() {
            fields.retain(|_, value| !value.is_null());
        }
        if raw.get("text").is_none() && raw.get("thoughtSignature").is_some() {
            self.close_text(sink)?;
            let state = crate::replay::gemini::state(&raw, &self.binding)?;
            // An empty signed part still owns replay state at this position.
            sink.text_delta("");
            sink.close_text_with_state(state);
            return Ok(());
        }
        let part = crate::replay::gemini::part(&raw)?;
        let thought = part["thought"] == true;
        let text = part["text"].as_str().ok_or("Gemini part has no text")?;
        let merge = self.text.as_ref().is_some_and(|held| {
            (held["thought"] == true) == thought
                && held.get("thoughtSignature").is_none()
                && part.get("thoughtSignature").is_none()
        });
        if !merge {
            self.close_text(sink)?;
            // Only a signed part is retained, and a signed part never merges,
            // so merged text streams through without being held.
            self.text = Some(part.clone());
        }
        if thought {
            sink.reasoning_delta(text);
        } else {
            sink.text_delta(text);
        }
        Ok(())
    }
    fn close_text(&mut self, sink: &mut DecodeSink<'_>) -> Result<(), &'static str> {
        let Some(part) = self.text.take() else {
            return Ok(());
        };
        let state = if part.get("thoughtSignature").is_some() {
            crate::replay::gemini::state(&part, &self.binding)?
        } else {
            crate::AdapterState::none()
        };
        if part["thought"] == true {
            sink.close_reasoning_with_state(state);
        } else {
            sink.close_text_with_state(state);
        }
        Ok(())
    }
    pub(crate) fn finish(&mut self, sink: &mut DecodeSink<'_>) {
        if let Some(finish) = self.finish.take() {
            sink.terminal(finish, self.usage.take());
        }
    }
}

fn fail_frame(error: &Value, sink: &mut DecodeSink<'_>) {
    let status = error["status"].as_str();
    let class = match status {
        Some("UNAUTHENTICATED" | "PERMISSION_DENIED") => Failure::Authentication,
        Some("RESOURCE_EXHAUSTED") => Failure::RateLimit { retry_after: None },
        Some("INTERNAL" | "UNAVAILABLE") => Failure::ProviderInternal { retry_after: None },
        Some("INVALID_ARGUMENT") => Failure::InvalidRequest,
        Some("NOT_FOUND") => Failure::NoRoute,
        _ => Failure::InvalidProviderOutput,
    };
    let mut detail = "Gemini returned an error in the stream".to_owned();
    if let Some(status) = status.map(str::trim).filter(|s| !s.is_empty()) {
        detail.push_str("; status: ");
        detail.push_str(status);
    }
    if let Some(code) = error["code"].as_u64() {
        detail.push_str(&format!("; code: {code}"));
    } else if let Some(code) = error["code"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        detail.push_str("; code: ");
        detail.push_str(code);
    }
    if let Some(message) = error["message"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        detail.push_str("; message: ");
        detail.push_str(message);
    }
    let classification = crate::classify::gemini_context_classification(error);
    sink.fail_classified(class, classification, &detail);
}

fn present<'a>(value: &'a Value, field: &str) -> Option<&'a Value> {
    value.get(field).filter(|value| !value.is_null())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArgWalkContext {
    Frame,
    Candidates,
    Candidate,
    Content,
    Parts,
    Part(usize),
    FunctionCall(Option<usize>),
    Args,
    Normal,
}

enum ArgScanControl {
    Malformed,
    DuplicateKey,
}

struct RawArgScanner<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    arguments: BTreeMap<usize, &'a str>,
}

impl<'a> RawArgScanner<'a> {
    const MAX_DEPTH: usize = 128;

    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            arguments: BTreeMap::new(),
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn scan_string_raw(&mut self) -> Result<&'a str, ArgScanControl> {
        let start = self.pos;
        if self.peek() != Some(b'"') {
            return Err(ArgScanControl::Malformed);
        }
        self.pos += 1;
        let mut escaped = false;
        while let Some(&b) = self.bytes.get(self.pos) {
            self.pos += 1;
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                return self
                    .src
                    .get(start..self.pos)
                    .ok_or(ArgScanControl::Malformed);
            }
        }
        Err(ArgScanControl::Malformed)
    }

    fn scan_value(&mut self, ctx: ArgWalkContext, depth: usize) -> Result<(), ArgScanControl> {
        if depth > Self::MAX_DEPTH {
            return Err(ArgScanControl::Malformed);
        }
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.scan_object(ctx, depth),
            Some(b'[') => self.scan_array(ctx, depth),
            Some(b'"') => {
                let _ = self.scan_string_raw()?;
                Ok(())
            }
            Some(_) => {
                while let Some(&b) = self.bytes.get(self.pos) {
                    if matches!(b, b',' | b']' | b'}' | b' ' | b'\t' | b'\r' | b'\n') {
                        break;
                    }
                    self.pos += 1;
                }
                Ok(())
            }
            None => Err(ArgScanControl::Malformed),
        }
    }

    fn scan_array(&mut self, ctx: ArgWalkContext, depth: usize) -> Result<(), ArgScanControl> {
        self.pos += 1;
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(());
        }
        let mut index = 0;
        loop {
            let elem_ctx = match ctx {
                ArgWalkContext::Candidates => ArgWalkContext::Candidate,
                ArgWalkContext::Parts => ArgWalkContext::Part(index),
                ArgWalkContext::Args => ArgWalkContext::Args,
                _ => ArgWalkContext::Normal,
            };
            self.scan_value(elem_ctx, depth + 1)?;
            index += 1;
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => return Err(ArgScanControl::Malformed),
            }
        }
    }

    fn scan_object(&mut self, ctx: ArgWalkContext, depth: usize) -> Result<(), ArgScanControl> {
        use std::collections::HashSet;

        self.pos += 1;
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(());
        }
        use ArgWalkContext as Walk;
        let mut seen = HashSet::new();
        loop {
            self.skip_ws();
            let raw_key = self.scan_string_raw()?;
            let decoded_key: std::borrow::Cow<'a, str> = if raw_key.as_bytes().contains(&b'\\') {
                std::borrow::Cow::Owned(
                    serde_json::from_str::<String>(raw_key)
                        .map_err(|_| ArgScanControl::Malformed)?,
                )
            } else {
                std::borrow::Cow::Borrowed(
                    raw_key
                        .get(1..raw_key.len().saturating_sub(1))
                        .ok_or(ArgScanControl::Malformed)?,
                )
            };
            let child_ctx = match (ctx, decoded_key.as_ref()) {
                (Walk::Frame, "candidates") => Walk::Candidates,
                (Walk::Candidate, "content") => Walk::Content,
                (Walk::Content, "parts") => Walk::Parts,
                (Walk::Part(index), "functionCall") => Walk::FunctionCall(Some(index)),
                (Walk::Args, _) | (Walk::FunctionCall(_), "args") => Walk::Args,
                (_, "functionCall") => Walk::FunctionCall(None),
                _ => Walk::Normal,
            };
            // Do not pair a raw argument with a different last-key-wins part.
            if (child_ctx != Walk::Normal || matches!(ctx, Walk::FunctionCall(_)))
                && !seen.insert(decoded_key)
            {
                return Err(ArgScanControl::DuplicateKey);
            }
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(ArgScanControl::Malformed);
            }
            self.pos += 1;
            self.skip_ws();
            let start = self.pos;
            self.scan_value(child_ctx, depth + 1)?;
            if let (Walk::FunctionCall(Some(index)), Walk::Args) = (ctx, child_ctx) {
                let raw = self
                    .src
                    .get(start..self.pos)
                    .ok_or(ArgScanControl::Malformed)?;
                self.arguments.insert(index, raw);
            }
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => return Err(ArgScanControl::Malformed),
            }
        }
    }
}

/// Reject duplicate JSON object keys inside any Gemini `functionCall` object or
/// its `args` subtree on the raw wire payload BEFORE `serde_json::Value`
/// (last-key-wins `BTreeMap`) can silently discard an earlier key.
fn scan_function_call_args(payload: &str) -> Result<BTreeMap<usize, &str>, &'static str> {
    let mut scanner = RawArgScanner::new(payload);
    match scanner.scan_value(ArgWalkContext::Frame, 0) {
        Ok(()) => Ok(scanner.arguments),
        Err(ArgScanControl::Malformed) => Ok(BTreeMap::new()),
        Err(ArgScanControl::DuplicateKey) => Err("Gemini functionCall.args repeated a JSON key"),
    }
}

#[cfg(test)]
mod dup_key_tests {
    use super::*;

    #[test]
    fn gemini_scanner_validates_duplicate_keys_and_defers_malformed_json() {
        for bad in [
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"path":"a.rs","path":"b.rs"}}}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"patch","args":{"meta":{"a":1,"a":2}}}}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"path":"a.rs","\u0070ath":"b.rs"}}}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"path":"a.rs"},"args":{"path":"b.rs"}}}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"patch","args":{"ops":[{"line":1,"line":2}]}}}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"edit","args":{"a":{"b":{"c":{"x":true,"x":false}}}}}}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","name":"shell","args":{"path":"a.rs"}}}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"text":"hi"},{"functionCall":{"name":"read","args":{"path":"a.rs"}}},{"functionCall":{"name":"edit","args":{"path":"a.rs","old":"x","old":"y"}}}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"write","args":{"a\"b":1,"a\u0022b":2}}}]}}]}"#,
            "{\n  \"candidates\": [{\"content\": {\"parts\": [{\"functionCall\": {\"name\": \"edit\", \"args\": {\"tags\": [\"a\", {\"k\": 1, \"k\": 2}]}}}]}}]\n}",
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"file":"a","\u0066ile":"b"}}}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"patch","args":{"patch":{"\u006Fps":1,"ops":2}}}}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"":1,"":2}}}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"path\\":"a","path\\":"b"}}}]}}]}"#,
        ] {
            assert!(scan_function_call_args(bad).is_err(), "{bad}");
        }
        let mut deep = String::from(
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"x","args":"#,
        );
        deep.push_str(&r#"{"k":"#.repeat(140));
        deep.push('1');
        deep.push_str(&"}".repeat(140));
        deep.push_str("}}]}}]}");
        for ok in [
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"path":"a.rs","offset":1}}}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"patch","args":{"ops":[{"path":"a.rs"},{"path":"b.rs"}]}}}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"list","args":{}}}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"text":"{\"functionCall\":{\"args\":{\"a\":1,\"a\":2}}}"},{"functionCall":{"name":"read","args":{"path":"a.rs","text":"{\"x\":1,\"x\":2}"}}}]}}]}"#,
            "{\n  \"candidates\": [\n    {\n      \"content\": {\n        \"parts\": [\n          {\n            \"functionCall\": {\n              \"name\": \"edit\",\n              \"args\": {\n                \"path\": \"src/lib.rs\",\n                \"replace_all\": false,\n                \"count\": 3,\n                \"ratio\": 1.5e-2,\n                \"meta\": null,\n                \"tags\": [\"a\", \"b\", {\"nested\": [1, 2, 3]}]\n              }\n            }\n          }\n        ]\n      }\n    }\n  ]\n}",
            r#"{"usageMetadata":{"promptTokenCount":1,"promptTokenCount":2},"candidates":[{"content":{"parts":[{"text":"ok"}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"file":"a","\u0066iles":"b"}}}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"path":"a.rs""#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"path":"\uZZZZ"}}}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"path":"a.rs" "offset":1}}}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"path":"a.rs",}}}]}}]}"#,
            deep.as_str(),
        ] {
            assert!(scan_function_call_args(ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn gemini_keeps_exact_decimal_tokens_at_each_call_position() {
        let mut dec = Decoder::new(ReplayBinding::fixture(), "1".into(), &[]);
        let (mut b, mut p, mut t) = (Default::default(), Default::default(), Default::default());
        let (mut u, mut end, mut us, mut w, mut inv) = (0, false, None, None, false);
        let mut sink = DecodeSink::new(
            &mut b, &mut p, &mut t, &mut u, &mut end, &mut us, &mut w, &mut inv,
        );
        dec.decode(r#"{"metadata":{"functionCall":{"args":{"offset":9}}},"candidates":[{"content":{"parts":[null,{"functionCall":{"name":"read","args":{"offset":2.0000000000000001}}},{"functionCall":{"args": {"offset":2.0}, "name":"read"}}]}}]}"#, &mut sink);
        let inputs: Vec<_> = p
            .into_iter()
            .filter_map(|f| match f {
                crate::AttemptFragment::ToolCalled { input, .. } => Some(input),
                _ => None,
            })
            .collect();
        assert_eq!(
            inputs,
            [r#"{"offset":2.0000000000000001}"#, r#"{"offset":2.0}"#]
        );
    }

    #[test]
    fn gemini_decoder_passes_unoffered_function_names_for_tier2_recovery(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let decode = |name: &str| {
            let mut dec = Decoder::new(ReplayBinding::fixture(), "1".into(), &[]);
            let (mut b, mut p, mut t) =
                (Default::default(), Default::default(), Default::default());
            let (mut u, mut end, mut us, mut w, mut inv) = (0, false, None, None, false);
            let mut sink = DecodeSink::new(
                &mut b, &mut p, &mut t, &mut u, &mut end, &mut us, &mut w, &mut inv,
            );
            let payload = json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":name,"args":{"path":"a.rs"}}}]}}]}).to_string();
            dec.decode(&payload, &mut sink);
            p
        };
        let ok = decode("edit");
        let (call, tool, input, state) = ok
            .into_iter()
            .find_map(|f| match f {
                crate::AttemptFragment::ToolCalled {
                    call,
                    tool,
                    input,
                    state,
                    ..
                } => Some((call, tool, input, state)),
                _ => None,
            })
            .ok_or("expected ToolCalled")?;
        assert_eq!(tool, "edit");
        let replay = crate::ProviderReplay::restore(
            grapt_types::ProviderId::new("google").ok_or("provider")?,
            grapt_types::ModelId::new("gemini-4-neon").ok_or("model")?,
            None,
            std::str::from_utf8(state.capture_bytes().ok_or("state")?)?,
        )?;
        let items = [
            crate::CodexInputItem::ProviderReplay(replay),
            crate::CodexInputItem::ToolCall {
                call: call.clone(),
                tool: crate::ToolName::new(tool).ok_or("tool")?,
                arguments: crate::CodexToolText::try_new(input)?,
            },
            crate::CodexInputItem::ToolOutput {
                call,
                output: crate::CodexToolText::try_new("denied".into())?,
                is_error: true,
            },
        ];
        assert!(crate::gemini::input::project(&items, "gemini-4-neon").is_ok());
        for bad in ["", "my tool", "default_api/edit", &"a".repeat(65)] {
            assert!(
                decode(bad).iter().any(|f| matches!(
                    f,
                    crate::AttemptFragment::ProviderFailure {
                        class: Failure::InvalidProviderOutput,
                        ..
                    }
                )),
                "{bad}"
            );
        }
        Ok(())
    }
}
