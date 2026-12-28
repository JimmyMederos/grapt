//! Builtin failure diagnostics: redact before bounding and keep the cause first.
use super::agent_followup::FOLLOWUP_TASK_TOOL;
use super::agent_spawn::SPAWN_AGENT_TOOL;
use super::redaction::{protection, redact, redact_whole, redact_with};
use super::*;

pub(crate) use grapt_engine::continuation::tool_policies::{
    native_failure_public_detail as public_detail, NATIVE_FAILURE_MAX_BYTES as MAX_BYTES,
};
const CAUSE_BYTES: usize = 640;
const STREAM_BYTES: usize = 1024;

fn builtin(tool: &str) -> bool {
    matches!(
        tool,
        SHELL_TOOL | READ_TOOL | EXEC_COMMAND | WRITE_STDIN | SANDBOX_ACCESS_TOOL
    )
}

pub(super) fn format(tool: &str, preparation: bool, raw: &str, credentials: &[String]) -> String {
    format_for_lens(
        tool,
        preparation,
        raw,
        credentials,
        &grapt_engine::tool_lens::LensVocabulary::canonical(),
    )
}

pub(super) fn format_for_lens(
    tool: &str,
    preparation: bool,
    raw: &str,
    credentials: &[String],
    vocabulary: &grapt_engine::tool_lens::LensVocabulary,
) -> String {
    format_protected(tool, preparation, raw, protection(credentials), vocabulary)
}

fn format_protected(
    tool: &str,
    preparation: bool,
    raw: &str,
    protection: Result<grapt_extensions::mcp::stderr_tail::Tail, &'static str>,
    vocabulary: &grapt_engine::tool_lens::LensVocabulary,
) -> String {
    if matches!(tool, SUBAGENT_TOOL | SPAWN_AGENT_TOOL | FOLLOWUP_TASK_TOOL) {
        // Every way a helper's call fails can quote its provider or its tools.
        return redact_whole(raw, protection);
    }
    if !builtin(tool) {
        if tool == EDIT_TOOL {
            if let Some(projected) = vocabulary.project_edit_failure(raw) {
                return projected;
            }
        }
        return raw.to_owned();
    }
    if let (Some(actual), Some(receipt)) = (sandbox::Receipt::parse(raw), sandbox::receipt(raw)) {
        let detail = receipt
            .get("error")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("sandbox refused; no fallback ran");
        let mut enforcement = sandbox::value(&actual.enforcement);
        if let Some(reason) = enforcement
            .get("reason")
            .and_then(serde_json::Value::as_str)
        {
            let redacted = redact(reason, &protection);
            enforcement["reason"] = serde_json::json!(encoded_slice(&redacted, CAUSE_BYTES, false));
        }
        let envelope = serde_json::json!({"enforcement":enforcement,"ran":actual.ran,"error":""});
        return diagnostic(
            tool,
            preparation,
            detail,
            &protection,
            Some(envelope),
            vocabulary,
        );
    }
    diagnostic(tool, preparation, raw, &protection, None, vocabulary)
}

fn diagnostic(
    tool: &str,
    preparation: bool,
    raw: &str,
    protection: &Result<grapt_extensions::mcp::stderr_tail::Tail, &'static str>,
    envelope: Option<serde_json::Value>,
    vocabulary: &grapt_engine::tool_lens::LensVocabulary,
) -> String {
    let class = if preparation {
        "preparation"
    } else if raw.starts_with("shell timed out after ") {
        "timeout"
    } else if raw.starts_with("shell exited with ")
        || (raw.starts_with("shell cleanup unconfirmed: ") && raw.contains("; shell exited with "))
    {
        "exit"
    } else if raw.contains("spawn failed") || raw.contains("startup") {
        "spawn"
    } else if tool == READ_TOOL {
        "read"
    } else {
        "execution"
    };
    let (before, stderr) = match raw.split_once("\n[stderr]\n") {
        Some((before, stderr)) => (before, Some(stderr)),
        None => (raw, None),
    };
    let (cause, captured) = match before.split_once("; captured output:") {
        Some((cause, captured)) => (cause, Some(captured)),
        None => (before, None),
    };
    // Without a stderr of its own, what was captured is both streams mixed.
    let stdout = stderr.and(captured);
    let stderr = stderr.unwrap_or("not observed");
    let projected_cause = if tool == READ_TOOL {
        project_read_cause(cause, vocabulary)
    } else {
        std::borrow::Cow::Borrowed(cause)
    };
    let cause = redact_with(&projected_cause, protection, true);
    let stderr = redact(stderr, protection);
    let stdout = stdout.map(|stdout| redact(stdout.trim(), protection));
    let cause = head(&cause, CAUSE_BYTES);
    let stderr = tail(&stderr, STREAM_BYTES);
    let stdout = stdout.as_deref().map(|stdout| match stdout {
        "" => "(empty)",
        stdout => tail(stdout, STREAM_BYTES),
    });
    let correction;
    let next = if preparation && vocabulary.name_for(tool) != tool {
        correction = format!(
            "Correct the arguments for {}. This call did not execute.",
            vocabulary.name_for(tool)
        );
        correction.as_str()
    } else if preparation {
        "Correct the arguments; this call did not execute."
    } else if tool == READ_TOOL {
        "Check the path and file format, then adjust the read window."
    } else if !vocabulary.is_closed() || vocabulary.allows_builtin(EXEC_COMMAND) {
        "Check the reported effect before retrying; use exec_command for long-running work."
    } else {
        "Check the reported effect before retrying."
    };
    let render = |cause: &str, stdout: Option<&str>, stderr: &str| {
        let stdout = stdout.map_or_else(String::new, |tail| format!("\nStdout tail: {tail}"));
        format!(
            "{tool} failed ({class})\nCause: {cause}{stdout}\nStderr tail: {stderr}\nNext: {next}"
        )
    };
    let wrap = |error: String| match &envelope {
        Some(envelope) => {
            let mut envelope = envelope.clone();
            envelope["error"] = serde_json::json!(error);
            envelope.to_string()
        }
        None => error,
    };
    // Reserve the immutable receipt, section labels and complete guidance first.
    // Each variable section then spends its actual JSON-escaped byte width: the
    // streams keep up to half, and share what the cause leaves evenly.
    let overhead = wrap(render("", stdout.map(|_| ""), "")).len();
    let available = MAX_BYTES.saturating_sub(overhead);
    let out_width = stdout.map_or(0, width);
    let streams = out_width + width(stderr);
    let cause = encoded_slice(cause, available - streams.min(available / 2), false);
    let left = available - width(cause);
    let out_budget = left - width(stderr).min(left / 2);
    let stdout = stdout.map(|stdout| encoded_slice(stdout, out_budget, true));
    let stderr = encoded_slice(stderr, left - stdout.map_or(0, width), true);
    wrap(render(cause, stdout, stderr))
}

/// The bytes `text` takes inside a JSON string.
fn width(text: &str) -> usize {
    text.chars().map(escaped).sum()
}

fn project_read_cause<'a>(
    cause: &'a str,
    vocabulary: &grapt_engine::tool_lens::LensVocabulary,
) -> std::borrow::Cow<'a, str> {
    let read_wire = vocabulary.name_for(READ_TOOL);
    let path_wire = vocabulary.wire_param_for(READ_TOOL, "path");
    if cause == "cannot apply line offset or limit to a raster image; call read with only path"
        && (read_wire != READ_TOOL || path_wire != "path")
    {
        return std::borrow::Cow::Owned(format!(
            "cannot apply line offset or limit to a raster image; call {read_wire} with only {path_wire}"
        ));
    }
    if let Some(dir) = cause
        .strip_prefix("read refuses directory ")
        .and_then(|rest| rest.strip_suffix("; use list"))
    {
        if !vocabulary.is_closed() || vocabulary.allows_builtin(LIST_TOOL) {
            let list_wire = vocabulary.name_for(LIST_TOOL);
            if read_wire != READ_TOOL || list_wire != LIST_TOOL {
                return std::borrow::Cow::Owned(format!(
                    "{read_wire} refuses directory {dir}; use {list_wire}"
                ));
            }
        } else {
            return std::borrow::Cow::Owned(format!("{read_wire} refuses directory {dir}"));
        }
    }
    std::borrow::Cow::Borrowed(cause)
}

fn escaped(character: char) -> usize {
    match character {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if c <= '\u{1f}' => 6,
        c => c.len_utf8(),
    }
}

fn encoded_slice(text: &str, budget: usize, from_end: bool) -> &str {
    let mut characters = text.char_indices();
    let mut used = 0;
    let mut boundary = if from_end { text.len() } else { 0 };
    while let Some((offset, character)) = if from_end {
        characters.next_back()
    } else {
        characters.next()
    } {
        let cost = escaped(character);
        if cost > budget.saturating_sub(used) {
            break;
        }
        used += cost;
        boundary = if from_end {
            offset
        } else {
            offset + character.len_utf8()
        };
    }
    if from_end {
        &text[boundary..]
    } else {
        &text[..boundary]
    }
}

fn head(text: &str, bytes: usize) -> &str {
    let mut end = bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn tail(text: &str, bytes: usize) -> &str {
    let mut start = text.len().saturating_sub(bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

pub(super) struct Stderr {
    protection: Result<grapt_extensions::mcp::stderr_tail::Tail, &'static str>,
    observed: usize,
    stream: &'static str,
    limit: usize,
}
impl Stderr {
    pub(super) fn new(credentials: &[String]) -> Self {
        Self::keeping(credentials, "stderr", 4096)
    }
    /// The last `limit` bytes of `stream`, which need not be stderr.
    pub(super) fn keeping(credentials: &[String], stream: &'static str, limit: usize) -> Self {
        Self {
            protection: protection(credentials).map(|tail| tail.keeping(limit)),
            observed: 0,
            stream,
            limit,
        }
    }
    pub(super) fn push(&mut self, bytes: &[u8]) {
        self.observed = self.observed.saturating_add(bytes.len());
        if let Ok(tail) = &mut self.protection {
            tail.push(bytes);
        }
    }
    pub(super) fn text(mut self) -> String {
        self.finish();
        self.kept()
    }
    /// The stream has ended.
    pub(super) fn finish(&mut self) {
        if let Ok(tail) = &mut self.protection {
            tail.finish();
        }
    }
    /// What is kept so far, safe to show anywhere: a value that may still
    /// turn out private is held back, and labelled ones are masked.
    pub(super) fn so_far(&self) -> String {
        redact(&self.kept(), &self.protection)
    }
    /// Whether [`Self::so_far`] leaves out something the stream carried.
    pub(super) fn omits(&self) -> bool {
        self.observed > self.limit
    }
    fn kept(&self) -> String {
        match &self.protection {
            Err(reason) => (*reason).to_owned(),
            Ok(tail) => {
                let text = tail.text_lines();
                // An evicted credential label must not leave its unlabelled
                // value visible. Drop the first partial line before publishing.
                if self.omits() {
                    let text = text.split_once('\n').map_or("", |(_, complete)| complete);
                    format!("[earlier {} omitted]\n{text}", self.stream)
                } else {
                    text
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Admission, settlement and an unbound seam fail outside the helper's own
    /// report; what they quote is masked where every failure is recorded.
    #[test]
    fn every_helper_failure_is_masked_whole() -> Result<(), std::env::VarError> {
        let secret = std::env::var("CARGO_MANIFEST_DIR")?;
        let names = ["CARGO_MANIFEST_DIR".to_owned()];
        let raw = format!("{}\nadmission quoted {secret}\nlast", "x".repeat(20_000));
        for tool in [SUBAGENT_TOOL, SPAWN_AGENT_TOOL, FOLLOWUP_TASK_TOOL] {
            for preparation in [false, true] {
                let shown = format(tool, preparation, &raw, &names);
                assert!(!shown.contains(&secret), "{tool}");
                assert!(shown.ends_with("admission quoted [private]\nlast"));
                assert!(shown.starts_with(&"x".repeat(20_000)));
            }
        }
        Ok(())
    }

    #[test]
    fn stderr_stream_redacts_before_eviction_and_keeps_the_actual_end() {
        let secret = format!("private-{}-end", "S".repeat(6000));
        let mut private = grapt_extensions::mcp::stderr_tail::Tail::default();
        private.protect(&secret);
        let mut stderr = Stderr {
            protection: Ok(private),
            observed: 0,
            stream: "stderr",
            limit: 4096,
        };
        stderr.push(&vec![b'x'; 600_000]);
        for chunk in secret.as_bytes().chunks(37) {
            stderr.push(chunk);
        }
        stderr.push(b"\nactual last stderr line\n");
        let text = stderr.text();
        assert!(text.ends_with("actual last stderr line"), "{text}");
        assert!(!text.contains("SSSS") && !text.contains("private-"));
        assert!(text.len() < 4200);
        let mut labelled = Stderr {
            protection: Ok(grapt_extensions::mcp::stderr_tail::Tail::default()),
            observed: 0,
            stream: "stderr",
            limit: 4096,
        };
        labelled.push(b"api_key=");
        labelled.push(&vec![b'K'; 8000]);
        labelled.push(b"\nlast complete line\n");
        let text = labelled.text();
        assert!(!text.contains("KKK"));
        assert!(text.contains("last complete line"));
    }

    /// Neither stream crowds the other out of a timed-out command's failure,
    /// and what either says of a credential stays private.
    #[test]
    fn a_timed_out_command_shows_the_end_of_both_streams() {
        for (stdout, stderr) in [
            ("FIRST-LINE".to_owned(), "to-stderr".to_owned()),
            (
                format!("{}\nFIRST-LINE", "\"o\\".repeat(2_000)),
                format!("{}\nto-stderr", "e".repeat(9_000)),
            ),
            (
                "api_key=PRIVATE_OUT\nFIRST-LINE".to_owned(),
                format!("{}\nto-stderr", "\u{754c}".repeat(3_000)),
            ),
        ] {
            let raw = format!(
                "shell timed out after 9 ms; captured output: {stdout}\n[stderr]\n{stderr}"
            );
            let sealed = sandbox::failure(&RealizedEnforcement::HarnessOnly, &raw, None);
            for detail in [protected(SHELL_TOOL, &raw), protected(SHELL_TOOL, &sealed)] {
                assert!(detail.len() <= MAX_BYTES, "{}", detail.len());
                let receipt = sandbox::receipt(&detail);
                let shown = receipt
                    .as_ref()
                    .and_then(|receipt| receipt["error"].as_str())
                    .unwrap_or(&detail);
                assert!(shown.contains("Cause: shell timed out after 9 ms\nStdout tail: "));
                assert!(shown.contains("FIRST-LINE\nStderr tail: "), "{shown}");
                assert!(shown.contains("to-stderr\nNext: "), "{shown}");
                assert!(!shown.contains("PRIVATE_OUT"), "{shown}");
            }
        }
        let silent = "shell timed out after 9 ms; captured output: \n[stderr]\n";
        assert!(protected(SHELL_TOOL, silent).contains("\nStdout tail: (empty)\n"));
    }

    fn protected(tool: &str, raw: &str) -> String {
        format_protected(
            tool,
            false,
            raw,
            Ok(grapt_extensions::mcp::stderr_tail::Tail::default()),
            &grapt_engine::tool_lens::LensVocabulary::canonical(),
        )
    }

    /// A classified native failure keeps its cause and is public only to its
    /// own native tool and alias.
    fn assert_census_case(tool: &str, raw: &str, class: &str, cause: &str) {
        let detail = protected(tool, raw);
        assert!(detail.contains(&format!("({class})")) && detail.contains(cause));
        let actions: &[&str] = match tool {
            READ_TOOL => &["read", "list"],
            EXEC_COMMAND => &["shell", grapt_permission::SANDBOX_MSYS_ACTION],
            WRITE_STDIN => &["shell", "shell.poll"],
            _ => &["shell"],
        };
        for action in actions.iter().copied().map(Some).chain([None]) {
            assert_eq!(
                public_detail(tool, action, true, &detail),
                Some(detail.as_str())
            );
        }
        assert_eq!(
            public_detail("mcp_shell", Some("shell"), true, &detail),
            None
        );
        assert_eq!(
            public_detail(tool, Some("mcp_foreign"), true, &detail),
            None
        );
        assert_eq!(public_detail(tool, Some("shell"), false, &detail), None);
    }

    /// The sealed receipt for `raw` stays bounded, keeps cause, stderr end and
    /// guidance, and carries no credential.
    fn assert_sealed_receipt_keeps_diagnostic(
        raw: &str,
        enforcement: &RealizedEnforcement,
        cause: &str,
    ) {
        let raw = raw.replacen(
            "; captured output:",
            &format!(" {cause}; captured output:"),
            1,
        );
        let sealed = sandbox::failure(enforcement, &raw, None);
        let detail = protected(SHELL_TOOL, &sealed);
        assert!(
            detail.len() <= MAX_BYTES,
            "encoded failure receipt exceeded bound"
        );
        let receipt = sandbox::receipt(&detail)
            .unwrap_or_else(|| panic!("sealed failure receipt was malformed"));
        let error = receipt["error"]
            .as_str()
            .unwrap_or_else(|| panic!("sealed failure diagnostic missing"));
        assert!(error.starts_with("shell failed (timeout)\nCause: "));
        assert!(error.contains("1 ms"), "sealed receipt lost cause");
        assert!(
            error.contains("last failure"),
            "sealed receipt lost stderr end"
        );
        assert!(
            error.ends_with("use exec_command for long-running work."),
            "sealed receipt lost Next guidance"
        );
        assert!(
            !detail.contains("PRIVATE_AUTH")
                && !detail.contains("PRIVATE_KEY")
                && !detail.contains("PRIVATE_BACKEND")
        );
        assert_eq!(
            receipt["enforcement"]["kind"],
            sandbox::value(enforcement)["kind"]
        );
        assert!(receipt["ran"].is_null());
    }

    #[test]
    fn census_native_failures_keep_cause_exit_and_stderr_without_credentials() {
        for (tool, raw, class, cause) in [
            (
                SHELL_TOOL,
                "shell exited with exit status: 7; captured output: ignored\n[stderr]\nlink failed",
                "exit",
                "exit status: 7",
            ),
            (
                SHELL_TOOL,
                "shell timed out after 30000 ms; captured output: ignored\n[stderr]\nstill waiting",
                "timeout",
                "30000 ms",
            ),
            (
                READ_TOOL,
                "read content is not UTF-8 at line 60",
                "read",
                "line 60",
            ),
        ] {
            assert_census_case(tool, raw, class, cause);
        }
        for tool in [EXEC_COMMAND, WRITE_STDIN] {
            let cause = "executable unavailable";
            assert_census_case(
                tool,
                "terminal spawn failed: executable unavailable",
                "spawn",
                cause,
            );
        }
        let raw = format!("shell timed out after 1 ms; captured output: ignored\n[stderr]\n{}\nAuthorization: Bearer PRIVATE_AUTH\napi_key=PRIVATE_KEY\n{}\nlast failure", "x".repeat(9000), "語".repeat(900));
        let detail = protected(SHELL_TOOL, &raw);
        assert!(detail.len() <= MAX_BYTES);
        assert!(detail.contains("1 ms") && detail.contains("last failure"));
        assert!(!detail.contains("PRIVATE_AUTH") && !detail.contains("PRIVATE_KEY"));
        assert!(!detail.chars().any(|c| c.is_control() && c != '\n'));
        // The same diagnostic must survive sealing, including expensive JSON
        // escaping and a degraded reason competing for the failure byte limit.
        for enforcement in [
            RealizedEnforcement::HarnessOnly,
            RealizedEnforcement::PlatformSandbox {
                backend: "mxc".into(),
            },
            RealizedEnforcement::Degraded {
                backend: "mxc".into(),
                reason: format!(
                    "API unavailable {}\napi_key=PRIVATE_BACKEND",
                    "\"\\界\n".repeat(900)
                ),
            },
        ] {
            for cause in [String::new(), "\"\\界".repeat(900)] {
                assert_sealed_receipt_keeps_diagnostic(&raw, &enforcement, &cause);
            }
        }
    }

    #[test]
    fn read_failure_cause_projects_wire_names_and_keeps_public_header() -> Result<(), String> {
        use grapt_types::tool_lens::{HostShell, LensId, LensPin, LensVersion};
        let g = crate::tools::selection::compile_builtin_lens_for_pin(
            LensPin::new(LensId::Google, LensVersion::V1, HostShell::PosixSh),
            grapt_provider::ProtocolFamily::GoogleGemini,
            false,
            None,
        )
        .map_err(|e| e.to_string())?;
        let a = crate::tools::selection::compile_builtin_lens_for_pin(
            LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::PosixSh),
            grapt_provider::ProtocolFamily::AnthropicMessages,
            false,
            None,
        )
        .map_err(|e| e.to_string())?;
        let (dir_raw, img_raw) = (
            "read refuses directory src; use list",
            "cannot apply line offset or limit to a raster image; call read with only path",
        );
        let g_dir = format_for_lens(READ_TOOL, false, dir_raw, &[], g.vocabulary());
        assert!(
            g_dir.starts_with(
                "read failed (read)
"
            ) && g_dir.contains("read_file refuses directory src; use list_directory")
                && public_detail(READ_TOOL, None, true, &g_dir).is_some(),
            "{g_dir}"
        );
        assert!(
            format_for_lens(READ_TOOL, false, img_raw, &[], g.vocabulary())
                .contains("call read_file with only file_path")
        );
        assert!(
            format_for_lens(READ_TOOL, false, dir_raw, &[], a.vocabulary())
                .contains("Read refuses directory src; use list")
        );
        let only_read: Vec<_> = g
            .definitions()
            .iter()
            .filter(|d| d.name == "read_file")
            .cloned()
            .collect();
        let no_list = format_for_lens(
            READ_TOOL,
            false,
            dir_raw,
            &[],
            &g.vocabulary().retain_offered(&only_read),
        );
        assert!(
            no_list.contains(
                "read_file refuses directory src
"
            ) && !no_list.contains("use list"),
            "{no_list}"
        );
        assert!(protected(READ_TOOL, dir_raw).contains(dir_raw));
        Ok(())
    }
}
