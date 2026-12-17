//! Structured execution receipts and enforcement payloads for sandboxed commands.
//! Per-call enforcement is retained outside mutable hook results until capture.

use grapt_types::RealizedEnforcement;

pub(crate) fn backend() -> &'static str {
    if cfg!(target_os = "linux") {
        "bwrap"
    } else if cfg!(target_os = "macos") {
        "seatbelt"
    } else {
        "mxc"
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn unsupported_platform_refusal() -> String {
    if cfg!(target_os = "macos") {
        refusal(
            &degraded("macOS Seatbelt shell containment is not wired into this build"),
            "macOS Seatbelt sandbox unavailable; no command ran; set \"sandbox\": {\"enabled\": false} in user grapt.json to opt out",
        )
    } else {
        refusal(
            &degraded("OS shell containment is unavailable on this platform"),
            "sandbox unavailable; no command ran; set \"sandbox\": {\"enabled\": false} in user grapt.json to opt out",
        )
    }
}

// Each reason byte may expand to a six-byte JSON escape.
pub(crate) const MAX_REASON: usize = 2048;
#[cfg(any(windows, target_os = "linux"))]
pub(crate) const MAX_ACK: usize = 6 * MAX_REASON + 256;

pub fn degraded(reason: impl Into<String>) -> RealizedEnforcement {
    let mut reason = reason.into();
    while reason.len() > MAX_REASON {
        reason.pop();
    }
    RealizedEnforcement::Degraded {
        backend: backend().into(),
        reason,
    }
}

pub fn value(enforcement: &RealizedEnforcement) -> serde_json::Value {
    match enforcement {
        RealizedEnforcement::HarnessOnly => serde_json::json!({"kind":"harness_only"}),
        RealizedEnforcement::PlatformSandbox { backend } => {
            serde_json::json!({"kind":"platform_sandbox","backend":backend})
        }
        RealizedEnforcement::Degraded { backend, reason } => {
            serde_json::json!({"kind":"degraded","backend":backend,"reason":reason})
        }
    }
}

/// Refusals retain structured enforcement even when no process handle exists.
/// The existing failure artifact is their durable record.
pub fn refusal(enforcement: &RealizedEnforcement, detail: &str) -> String {
    failure(enforcement, detail, Some(false))
}

pub fn failure(enforcement: &RealizedEnforcement, detail: &str, ran: Option<bool>) -> String {
    failure_value(enforcement, detail, ran).to_string()
}

pub fn failure_value(
    enforcement: &RealizedEnforcement,
    detail: &str,
    ran: Option<bool>,
) -> serde_json::Value {
    serde_json::json!({"enforcement":value(enforcement),"ran":ran,"error":detail})
}

/// A sandbox start that did not run the command, rendered as the structured
/// receipt the shell tool records. A failure observed here keeps its cause.
#[derive(Debug)]
pub struct StartFailure {
    receipt: serde_json::Value,
    cause: Option<Box<dyn std::error::Error + Send + Sync>>,
}

impl StartFailure {
    /// Only an explicit negative receipt proves that the command never ran.
    pub fn never_started(&self) -> bool {
        self.receipt["ran"] == false
    }

    /// Preserve the effect witness when process cleanup also failed.
    pub fn with_cleanup(mut self, cleanup: &str) -> Self {
        let detail = self.receipt["error"]
            .as_str()
            .or_else(|| self.receipt["enforcement"]["reason"].as_str())
            .unwrap_or("sandbox startup failed");
        self.receipt["error"] = serde_json::json!(format!("{detail}; cleanup: {cleanup}"));
        self
    }

    /// The helper's own degraded receipt, relayed unchanged.
    #[cfg(any(target_os = "linux", windows))]
    pub(crate) fn reported(receipt: serde_json::Value) -> Self {
        Self {
            receipt,
            cause: None,
        }
    }

    /// A degraded start observed by this process.
    #[cfg(any(target_os = "linux", windows))]
    pub(crate) fn observed(cause: impl std::error::Error + Send + Sync + 'static) -> Self {
        let detail = cause.to_string();
        Self {
            receipt: failure_value(&degraded(detail.as_str()), &detail, None),
            cause: Some(Box::new(cause)),
        }
    }
}

impl std::fmt::Display for StartFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.receipt.fmt(formatter)
    }
}

impl std::error::Error for StartFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.cause
            .as_deref()
            .map(|cause| cause as &(dyn std::error::Error + 'static))
    }
}

/// Internal interpolation consumes command bytes; the durable artifact keeps
/// their execution receipt. Other tools never use this envelope unwrapping.
pub fn command_text(text: &str) -> Result<String, CommandTextError> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(CommandTextError::Malformed)?;
    if value.get("enforcement").is_none()
        || value.get("ran").and_then(serde_json::Value::as_bool) != Some(true)
    {
        return Err(CommandTextError::NotRunning);
    }
    value
        .get("output")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or(CommandTextError::NoOutput)
}

/// Why a shell receipt yields no command output to interpolate.
#[derive(Debug, thiserror::Error)]
pub enum CommandTextError {
    #[error("shell receipt is malformed")]
    Malformed(#[source] serde_json::Error),
    #[error("shell receipt does not record a running command")]
    NotRunning,
    #[error("shell receipt has no command output")]
    NoOutput,
}

pub fn receipt(raw: &str) -> Option<serde_json::Value> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let enforcement = value.get("enforcement")?;
    match enforcement.get("kind")?.as_str()? {
        "harness_only" => {}
        "platform_sandbox" | "degraded"
            if matches!(
                enforcement.get("backend")?.as_str()?,
                "mxc" | "bwrap" | "seatbelt"
            ) => {}
        _ => return None,
    }
    value.get("ran")?;
    Some(value)
}

/// Why a command result could not be enclosed in its execution receipt.
#[derive(Debug, thiserror::Error)]
pub enum ReceiptError {
    #[error("command output is not UTF-8: {0}")]
    OutputNotUtf8(#[source] std::str::Utf8Error),
    #[error("execution receipt bound exceeds usize")]
    BoundUsize(#[source] std::num::TryFromIntError),
    #[error("{0}")]
    Encode(#[from] serde_json::Error),
    #[error("command output exceeds its complete execution receipt bound")]
    MachineBound,
    #[error("execution result exceeds its receipt bound")]
    ResultBound,
    #[error("execution metadata exceeds receipt bound")]
    MetadataBound,
    #[error("execution receipt exceeds its bound")]
    ReceiptBound,
    #[error("{0}")]
    ProjectionNotUtf8(#[source] std::string::FromUtf8Error),
}

#[derive(Debug, Clone)]
pub struct Receipt {
    pub enforcement: RealizedEnforcement,
    pub ran: Option<bool>,
}

impl Receipt {
    pub fn pending(enabled: bool) -> Self {
        Self {
            enforcement: if enabled {
                degraded("command did not reach the sandbox backend")
            } else {
                RealizedEnforcement::HarnessOnly
            },
            ran: Some(false),
        }
    }

    pub fn started(enforcement: RealizedEnforcement) -> Self {
        Self {
            enforcement,
            ran: Some(true),
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let receipt = receipt(raw)?;
        let enforcement = &receipt["enforcement"];
        let enforcement = match enforcement["kind"].as_str()? {
            "harness_only" => RealizedEnforcement::HarnessOnly,
            "platform_sandbox" => RealizedEnforcement::PlatformSandbox {
                backend: enforcement["backend"].as_str()?.into(),
            },
            "degraded" => RealizedEnforcement::Degraded {
                backend: enforcement["backend"].as_str()?.into(),
                reason: enforcement["reason"].as_str()?.into(),
            },
            _ => return None,
        };
        let ran = match &receipt["ran"] {
            serde_json::Value::Null => None,
            serde_json::Value::Bool(ran) => Some(*ran),
            _ => return None,
        };
        Some(Self { enforcement, ran })
    }

    /// Shell callbacks keep their command-output contract. Structured terminal
    /// reports keep their other fields; callbacks cannot alter this receipt.
    pub fn output(
        &self,
        output: Vec<u8>,
        shell: bool,
        machine: bool,
        bound: u64,
    ) -> Result<Vec<u8>, ReceiptError> {
        let text = match std::str::from_utf8(&output) {
            Ok(text) => std::borrow::Cow::Borrowed(text),
            Err(error) if machine => return Err(ReceiptError::OutputNotUtf8(error)),
            Err(_) => std::borrow::Cow::Owned(format!(
                "{}\n[tool output projection: invalid UTF-8 bytes were replaced explicitly]",
                String::from_utf8_lossy(&output)
            )),
        };
        let mut result = if shell {
            serde_json::json!({"output":text})
        } else {
            serde_json::from_slice::<serde_json::Value>(&output)
                .ok()
                .filter(serde_json::Value::is_object)
                .unwrap_or_else(|| serde_json::json!({"output":text}))
        };
        result["enforcement"] = value(&self.enforcement);
        result["ran"] = serde_json::json!(self.ran);
        let bound = usize::try_from(bound).map_err(ReceiptError::BoundUsize)?;
        bounded(result, bound, machine)
    }

    pub fn error(&self, detail: &str) -> String {
        let structured = receipt(detail);
        let detail = structured
            .as_ref()
            .and_then(|value| {
                value
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .or_else(|| {
                        value["enforcement"]
                            .get("reason")
                            .and_then(serde_json::Value::as_str)
                    })
            })
            .unwrap_or(detail);
        failure(&self.enforcement, detail, self.ran)
    }
}

// Account for JSON escaping while retaining both output ends, including the
// command's exit paragraph. Every pass is linear and bounded by captured output.
fn retained(text: &str, budget: usize) -> (&str, &str) {
    let mut head = 0;
    let mut used = 0;
    for (offset, character) in text.char_indices() {
        let cost = escaped(character);
        if used + cost > budget / 2 {
            break;
        }
        used += cost;
        head = offset + character.len_utf8();
    }
    let mut tail = text.len();
    for (offset, character) in text.char_indices().rev() {
        if offset < head || used + escaped(character) > budget {
            break;
        }
        used += escaped(character);
        tail = offset;
    }
    (&text[..head], &text[tail..])
}

fn escaped(character: char) -> usize {
    match character {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{0008}' | '\u{000c}' => 2,
        c if c <= '\u{001f}' => 6,
        c => c.len_utf8(),
    }
}

/// Bound the complete envelope, including JSON escaping and execution metadata.
fn bounded(
    mut result: serde_json::Value,
    bound: usize,
    machine: bool,
) -> Result<Vec<u8>, ReceiptError> {
    let encoded = serde_json::to_vec(&result)?;
    if encoded.len() <= bound {
        return Ok(encoded);
    }
    if machine {
        return Err(ReceiptError::MachineBound);
    }
    let output = result
        .get_mut("output")
        .map(serde_json::Value::take)
        .and_then(|value| value.as_str().map(str::to_owned))
        .ok_or(ReceiptError::ResultBound)?;
    result["output"] = serde_json::json!("");
    let overhead = serde_json::to_vec(&result)?.len();
    let available = bound
        .checked_sub(overhead + 256)
        .ok_or(ReceiptError::MetadataBound)?;
    let (head, tail) = retained(&output, available);
    let omitted = output.len() - head.len() - tail.len();
    result["output"] = serde_json::json!(format!(
        "{head}\n[shell: omitted {omitted} output bytes to retain execution receipt]\n{tail}"
    ));
    result["omitted_output_bytes"] = serde_json::json!(omitted);
    let encoded = serde_json::to_vec(&result)?;
    if encoded.len() > bound {
        return Err(ReceiptError::ReceiptBound);
    }
    Ok(encoded)
}

pub fn project(raw: &str, bound: usize) -> Option<Result<String, ReceiptError>> {
    let result = receipt(raw)?;
    Some(
        bounded(result, bound, false)
            .and_then(|bytes| String::from_utf8(bytes).map_err(ReceiptError::ProjectionNotUtf8)),
    )
}
