//! Provider-neutral status, retry-after and failure-fragment classification.
//!
//! Shared with the ChatGPT/Codex route because the mapping is
//! not Codex's: HTTP 401 is authentication and 429 is a rate limit on the
//! OpenAI Responses route, on Anthropic Messages, and on every
//! OpenAI-compatible endpoint this crate now serves. Three private copies of
//! one table would be three places for the classes to drift apart, and the
//! retry law that reads them (`ProviderFailureClass::is_retryable`) is single.
//!
//! Route-SPECIFIC classification stays with its adapter: Anthropic's
//! `overloaded_error` and the compat routes' vendor error bodies are decoded by
//! the adapter that understands them, and reach the runtime through these same
//! classes.

use std::time::Duration;

use crate::error_mask::MAX_ERROR_BYTES;

use crate::fragment::{AdapterState, AttemptFragment, FailureClassification, ProviderFailureClass};

/// OpenAI-family overflow requires the exact machine code.
/// Diagnostic prose, malformed JSON and unknown codes never supply that proof.
pub(crate) fn is_body_size_code(value: &serde_json::Value) -> bool {
    ["code", "type"].iter().any(|key| {
        matches!(
            value[*key].as_str(),
            Some(
                "request_too_large"
                    | "request_too_large_error"
                    | "payload_too_large"
                    | "request_entity_too_large"
            )
        )
    })
}

pub(crate) fn context_classification(value: &serde_json::Value) -> Option<FailureClassification> {
    (is_body_size_code(value) || value["code"].as_str() == Some("context_length_exceeded"))
        .then_some(FailureClassification::ContextOverflow)
}

/// Machine words local and third-party OpenAI-compatible servers use for a
/// request that does not fit the model's context window.
///
/// Each is a word the server documents or emits verbatim: OpenAI's code,
/// llama.cpp's typed `exceed_context_size_error`, and the code some gateways
/// spell after it. A server that only sends prose is matched by
/// [`COMPAT_OVERFLOW_PHRASES`] instead. Matching is exact and case-insensitive;
/// a vendor's unrecognized text stays unclassified rather than being guessed
/// at. A false overflow would compact and rebuild a healthy session, so the set
/// stays closed and short.
const COMPAT_OVERFLOW_CODES: &[&str] = &["context_length_exceeded", "exceed_context_size_error"];

/// Prose that names the request's own input overflowing the window. Every
/// phrase here is produced only by an input overflow, so an output-budget
/// refusal cannot match: `max_tokens is too large`, `unsupported_parameter`
/// and a bare `too many tokens` do not either.
///
/// Anthropic's own wording is deliberately absent: it belongs to that route's
/// typed classifier, and matching it here would blur which route said what.
const COMPAT_OVERFLOW_PHRASES: &[&str] = &[
    "exceeds the available context size",
    "exceeds the context length",
    "exceeded the context length",
    "input length exceeds the context length",
    "context length exceeded",
];

/// The statement of the window alone: vLLM opens both refusals with it, so on
/// its own it proves nothing. It classifies only beside a prompt figure and away
/// from an output budget — see [`compat_context_classification`].
const COMPAT_WINDOW_PHRASE: &str = "maximum context length is";

/// Words that mark a refusal as the output budget rather than the prompt:
/// vLLM asks the caller to lower these when the request is only too long
/// because of what it asked the model to write.
const COMPAT_OUTPUT_WORDS: &[&str] = &[
    "output tokens",
    "completion tokens",
    "max_tokens",
    "max_completion_tokens",
];

/// The prompt is named as the part that overflowed, as vLLM spells it
/// (`30000 in the messages`).
const COMPAT_PROMPT_PHRASES: &[&str] = &["in the messages", "in the prompt", "prompt contains"];

/// The longest vendor message inspected for overflow prose. A longer one is
/// diagnostic text, not a classification input.
const COMPAT_MESSAGE_BYTES: usize = 2 * 1024;

/// Overflow on an OpenAI-compatible route, where servers predate or diverge
/// from OpenAI's exact code.
///
/// The body is the error object itself, or the string some servers put at
/// `error` for the whole failure (Ollama's shape). Only the bounded sets above
/// classify; everything else stays unclassified and the status decides the
/// class, exactly as before.
///
/// The window statement on its own is not proof. vLLM opens its output-budget
/// refusal with the same sentence, so that phrase counts only when the message
/// names the prompt as the overflowing part and names no output budget.
/// Compacting on the output-budget refusal would spend a summary and a reload
/// and then fail anyway.
pub(crate) fn compat_context_classification(
    value: &serde_json::Value,
) -> Option<FailureClassification> {
    if let Some(classification) = context_classification(value) {
        return Some(classification);
    }
    let input_parameter =
        value.get("param").and_then(serde_json::Value::as_str) == Some("input_tokens");
    let text = match value {
        serde_json::Value::String(text) => text.as_str(),
        serde_json::Value::Object(_) => {
            let named = [value.get("code"), value.get("type")]
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
                .any(|word| {
                    COMPAT_OVERFLOW_CODES
                        .iter()
                        .any(|code| code.eq_ignore_ascii_case(word))
                });
            if named {
                return Some(FailureClassification::ContextOverflow);
            }
            value
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
        }
        _ => return None,
    };
    if text.len() > COMPAT_MESSAGE_BYTES {
        return None;
    }
    let text = text.to_ascii_lowercase();
    let names = |set: &[&str]| set.iter().any(|phrase| text.contains(phrase));
    let input_overflow = names(COMPAT_OVERFLOW_PHRASES)
        || (text.contains(COMPAT_WINDOW_PHRASE)
            && names(COMPAT_PROMPT_PHRASES)
            && (input_parameter || !names(COMPAT_OUTPUT_WORDS) || prompt_exceeds_window(&text)));
    input_overflow.then_some(FailureClassification::ContextOverflow)
}

/// vLLM's modern error states both sizes even when it also names output tokens.
fn prompt_exceeds_window(text: &str) -> bool {
    let count = |text: &str| text.split_whitespace().next()?.parse::<u64>().ok();
    let Some((_, window)) = text.split_once(COMPAT_WINDOW_PHRASE) else {
        return false;
    };
    let Some((_, prompt)) = window.split_once("prompt contains") else {
        return false;
    };
    let prompt = prompt.trim_start();
    match (
        count(window),
        count(prompt.strip_prefix("at least ").unwrap_or(prompt)),
    ) {
        (Some(window), Some(prompt)) => prompt > window,
        _ => false,
    }
}

fn authentication_code(code: &str) -> bool {
    matches!(
        code,
        "invalid_api_key" | "authentication_error" | "permission_error"
    )
}

pub(crate) fn authentication_error(error: &serde_json::Value) -> bool {
    ["code", "type"]
        .iter()
        .any(|key| error[*key].as_str().is_some_and(authentication_code))
}

fn quota_code(code: &str) -> bool {
    matches!(
        code,
        "insufficient_quota"
            | "billing_error"
            | "usage_limit_reached"
            | "credit_balance_exhausted"
            | "organization_spend_limit_exceeded"
            | "project_spend_limit_exceeded"
            | "organization_usage_limit_exceeded"
            | "subscription_sharing_usage_limit_exceeded"
    )
}

pub(crate) fn quota_classification(value: &serde_json::Value) -> Option<FailureClassification> {
    let quota = [value.get("code"), value.get("type")]
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .any(quota_code);
    quota.then(|| FailureClassification::UsageLimit {
        reset: value
            .get("resets_at")
            .and_then(serde_json::Value::as_u64)
            .and_then(grapt_types::provider_limit::ProviderLimitReset::from_unix_seconds),
    })
}

/// Anthropic uses a typed invalid request with a stable overflow message,
/// optionally followed by token counts. Other invalid requests stay terminal.
pub(crate) fn anthropic_context_classification(
    value: &serde_json::Value,
) -> Option<FailureClassification> {
    let invalid_request =
        value.get("type").and_then(serde_json::Value::as_str) == Some("invalid_request_error");
    let overflow_message = value
        .get("message")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|message| {
            message == "prompt is too long" || message.starts_with("prompt is too long: ")
        });
    (invalid_request && overflow_message).then_some(FailureClassification::ContextOverflow)
}

pub(crate) fn gemini_context_classification(
    error: &serde_json::Value,
) -> Option<FailureClassification> {
    let invalid = error["status"].as_str() == Some("INVALID_ARGUMENT")
        || (error["status"].is_null() && error["code"].as_u64() == Some(400));
    let message = bounded_error_message(error)?;
    (invalid
        && (message.starts_with("the input token count")
            && message.contains("exceeds the maximum number of tokens allowed")
            || message.starts_with("unable to submit request because the input token count is ")
                && message.contains(" but model only supports up to ")
            || message.starts_with("input token limit exceeded")))
    .then_some(FailureClassification::ContextOverflow)
}

pub(crate) fn bedrock_context_classification(
    error: &serde_json::Value,
) -> Option<FailureClassification> {
    let message = bounded_error_message(error)?;
    let message = message.trim_end_matches('.');
    (matches!(
        message,
        "input is too long for requested model" | "input is too long for the requested model"
    ) || message.starts_with("the input token count exceeds the maximum")
        || message.starts_with("input is too long: ")
        || message == "prompt is too long"
        || message.starts_with("prompt is too long: ")
        || message.starts_with("input length and `max_tokens` exceed context limit")
        || message.starts_with("the input length and `max_tokens` exceed context limit"))
    .then_some(FailureClassification::ContextOverflow)
}

fn bounded_error_message(error: &serde_json::Value) -> Option<String> {
    let text = error["message"].as_str()?;
    (text.len() <= COMPAT_MESSAGE_BYTES).then(|| text.trim().to_ascii_lowercase())
}

/// Which route's overflow vocabulary applies to an error body. Modelled as a
/// type, not a boolean: a third route must decide here rather than silently
/// inheriting another's classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverflowRoute {
    /// Anthropic Messages and its Vertex twin: a typed invalid-request message.
    Anthropic,
    /// OpenAI Responses and ChatGPT/Codex: the exact OpenAI machine code.
    Responses,
    /// OpenAI-compatible chat completions: the wider server set, with prose.
    Compatible,
    /// Google Gemini and Vertex GenerateContent.
    Gemini,
    /// Bedrock Converse validation errors.
    Bedrock,
    /// Only the shared machine code applies.
    Other,
}

/// Bounded overflow classification and allowlisted vendor machine words.
#[derive(Debug, Default)]
pub(crate) struct ErrorDetails {
    pub(crate) classification: Option<FailureClassification>,
    pub(crate) error_type: Option<VendorCode>,
    pub(crate) error_code: Option<VendorCode>,
    pub(crate) rejected_turn_state: bool,
    pub(crate) body_too_large: bool,
    pub(crate) transport_error: bool,
    pub(crate) text: Option<crate::MaskedErrorText>,
}

fn has_quota_code(value: &serde_json::Value) -> bool {
    ["code", "type"].iter().any(|key| {
        value
            .get(*key)
            .and_then(serde_json::Value::as_str)
            .is_some_and(quota_code)
    })
}

fn has_authentication_code(value: &serde_json::Value) -> bool {
    ["code", "type"].iter().any(|key| {
        value
            .get(*key)
            .and_then(serde_json::Value::as_str)
            .is_some_and(authentication_code)
    })
}

fn has_auth_or_quota_code(value: &serde_json::Value) -> bool {
    has_quota_code(value) || has_authentication_code(value)
}

fn select_code_envelope<'a>(
    nested: Option<&'a serde_json::Value>,
    top: Option<&'a serde_json::Value>,
) -> Option<&'a serde_json::Value> {
    let candidates = [nested, top];
    for predicate in [has_quota_code, has_authentication_code] {
        if let Some(found) = candidates.into_iter().flatten().find(|v| predicate(v)) {
            return Some(found);
        }
    }
    nested.filter(|v| v.is_object()).or(top).or(nested)
}

fn route_overflow_classification(
    route: OverflowRoute,
    value: &serde_json::Value,
) -> Option<FailureClassification> {
    let shared = context_classification(value);
    match route {
        OverflowRoute::Anthropic => shared.or_else(|| anthropic_context_classification(value)),
        OverflowRoute::Compatible => shared.or_else(|| compat_context_classification(value)),
        OverflowRoute::Gemini => shared.or_else(|| gemini_context_classification(value)),
        OverflowRoute::Bedrock => shared.or_else(|| bedrock_context_classification(value)),
        OverflowRoute::Responses | OverflowRoute::Other => shared,
    }
}

fn split_error_envelopes(
    parsed: Option<serde_json::Value>,
    status: u16,
    route: OverflowRoute,
) -> (Option<serde_json::Value>, Option<serde_json::Value>) {
    let Some(body) = parsed else {
        return (None, None);
    };
    let nested = body.get("error").filter(|error| !error.is_null()).cloned();
    let top = if body.is_object()
        && (status == 413
            || has_auth_or_quota_code(&body)
            || quota_classification(&body).is_some()
            || context_classification(&body).is_some()
            || matches!(route, OverflowRoute::Compatible | OverflowRoute::Bedrock))
    {
        Some(body)
    } else {
        None
    };
    (nested, top)
}

pub(crate) async fn error_details(
    response: &mut reqwest::Response,
    route: OverflowRoute,
    capture: Option<&crate::CredentialLease>,
) -> ErrorDetails {
    let classify = response.status().is_client_error();
    let overflow_status = matches!(response.status().as_u16(), 400 | 413 | 422);
    let mut oversized = response
        .content_length()
        .is_some_and(|length| length > MAX_ERROR_BYTES as u64);
    // The failure row shows an excerpt of the vendor's message for any failed
    // status, so a captured body is read whether or not it can classify. Without
    // a capture the body is read only when classification needs it.
    if capture.is_none() && (!classify || oversized) {
        return ErrorDetails::default();
    }
    let mut bytes = Vec::new();
    let mut complete = false;
    let mut transport_error = false;
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let keep = chunk.len().min(MAX_ERROR_BYTES.saturating_sub(bytes.len()));
                bytes.extend_from_slice(&chunk[..keep]);
                if keep < chunk.len() || oversized {
                    oversized = true;
                    break;
                }
            }
            Ok(None) => {
                complete = true;
                break;
            }
            Err(_) => {
                transport_error = true;
                break;
            }
        }
    }
    // A successful empty EOF is evidence. A failed read before any bytes is
    // unavailable and must not erase the preceding local diagnostic.
    let text = capture
        .filter(|_| complete || !bytes.is_empty())
        .map(|lease| lease.error_preview(&bytes));
    let parsed = if classify && complete && !oversized {
        serde_json::from_slice::<serde_json::Value>(&bytes).ok()
    } else {
        None
    };
    // Gateways can combine a scalar `error` string with typed top-level fields
    // (`code`, `type`) or return a bare top-level size/quota error. Keep both
    // the nested `error` member and eligible top-level objects so auth/quota
    // precedence and size codes are never masked by a scalar `error` member.
    let (nested, top) = split_error_envelopes(parsed, response.status().as_u16(), route);
    let classify_overflow = |value: &serde_json::Value| route_overflow_classification(route, value);
    let primary = select_code_envelope(nested.as_ref(), top.as_ref());
    let has_auth = [nested.as_ref(), top.as_ref()]
        .into_iter()
        .flatten()
        .any(has_authentication_code);
    match primary {
        Some(primary) => ErrorDetails {
            classification: if let Some(quota) = nested
                .as_ref()
                .and_then(quota_classification)
                .or_else(|| top.as_ref().and_then(quota_classification))
            {
                Some(quota)
            } else if has_auth {
                None
            } else if overflow_status {
                nested
                    .as_ref()
                    .and_then(&classify_overflow)
                    .or_else(|| top.as_ref().and_then(&classify_overflow))
            } else {
                None
            },
            rejected_turn_state: route == OverflowRoute::Responses
                && (["code", "type"].iter().any(|field| {
                    matches!(
                        primary.get(field).and_then(serde_json::Value::as_str),
                        Some("invalid_turn_state" | "expired_turn_state" | "stale_turn_state")
                    )
                }) || primary
                    .get("param")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|param| param.eq_ignore_ascii_case("x-codex-turn-state"))),
            body_too_large: [nested.as_ref(), top.as_ref()]
                .into_iter()
                .flatten()
                .any(is_body_size_code),
            transport_error,
            error_type: primary.get("type").and_then(VendorCode::from_json),
            error_code: primary.get("code").and_then(VendorCode::from_json),
            text,
        },
        None => ErrorDetails {
            transport_error,
            text,
            ..ErrorDetails::default()
        },
    }
}

// ---------------------------------------------------------------------------
// Status and transport classification
// ---------------------------------------------------------------------------

/// Classify a non-success status.
///
/// The response body is **never** read into the message. An error body on this
/// route can carry account-identifying text, and the master requires a
/// diagnostic to reveal "neither payload nor secret-dependent length", so the
/// message carries the status code and nothing that varies with the body.
pub(crate) fn classify_status(status: u16, retry_after: Option<Duration>) -> ProviderFailureClass {
    match status {
        401 | 403 | 498 => ProviderFailureClass::Authentication,
        402 => ProviderFailureClass::QuotaExceeded,
        400 | 413 | 422 => ProviderFailureClass::InvalidRequest,
        404 => ProviderFailureClass::NoRoute,
        // A request timeout says the exchange stalled before the provider
        // accepted it: nothing was generated, so it retries as a transport
        // failure under the same pre-output and attempt bounds.
        408 => ProviderFailureClass::Transport,
        429 => ProviderFailureClass::RateLimit { retry_after },
        500..=599 => ProviderFailureClass::ProviderInternal { retry_after },
        _ => ProviderFailureClass::InvalidProviderOutput,
    }
}

/// Existing allowlisted machine codes refine a client-error status; diagnostic
/// prose, unknown or incomplete bodies never change retry eligibility.
pub(crate) fn classify_error(
    status: u16,
    retry_after: Option<Duration>,
    details: &ErrorDetails,
) -> ProviderFailureClass {
    if (400..500).contains(&status) {
        if matches!(
            details.classification,
            Some(FailureClassification::UsageLimit { .. })
        ) {
            return ProviderFailureClass::QuotaExceeded;
        }
        let codes = [details.error_code.as_ref(), details.error_type.as_ref()];
        if codes.iter().flatten().any(|code| quota_code(code.as_str())) {
            return ProviderFailureClass::QuotaExceeded;
        }
        if codes
            .iter()
            .flatten()
            .any(|code| authentication_code(code.as_str()))
        {
            return ProviderFailureClass::Authentication;
        }
    }
    classify_status(status, retry_after)
}

/// A gateway can reject the body without returning any parseable details.
/// Authentication and quota decisions always take precedence over size.
pub(crate) fn refusal_classification(
    status: u16,
    class: &ProviderFailureClass,
    classification: Option<FailureClassification>,
) -> Option<FailureClassification> {
    match (class, classification) {
        (ProviderFailureClass::InvalidRequest, _) if status == 413 => {
            Some(FailureClassification::ContextOverflow)
        }
        (
            ProviderFailureClass::Authentication | ProviderFailureClass::QuotaExceeded,
            Some(FailureClassification::ContextOverflow),
        ) => None,
        (_, classification) => classification,
    }
}

/// Parse `Retry-After` as delta-seconds or IMF-fixdate HTTP-date.
///
/// When an HTTP-date is supplied, `reference_date` (from the response's `Date`
/// header) supplies the origin time so parsing stays pure and immune to local
/// clock skew. An unparseable value becomes `None`, which is truthful — the
/// adapter did not learn a delay — rather than a fabricated one.
///
/// **No cap is applied here, and that is a disclosed gap, not an oversight.**
/// A hostile or mistaken `Retry-After: 999999999` is handed to
/// `StepPolicy::delay_for`, which owns the policy ceiling.
/// A provider's own machine word for an error (`error.type` or `error.code`),
/// kept only when it is one this crate already knows: a documented error
/// type or code from the routes it serves, or an integer HTTP status code.
/// Any other value is recorded as `unlisted`, never as itself. A
/// provider-controlled string, however short, can carry request or account
/// text, and the master requires a diagnostic to reveal "neither payload nor
/// secret-dependent length"; every value written here comes from this list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorCode(String);

impl VendorCode {
    /// Documented Anthropic and OpenAI-family error types and codes.
    const KNOWN: &'static [&'static str] = &[
        "api_error",
        "authentication_error",
        "billing_error",
        "context_length_exceeded",
        "credit_balance_exhausted",
        "insufficient_quota",
        "invalid_api_key",
        "invalid_request_error",
        "invalid_value",
        "model_not_found",
        "not_found_error",
        "organization_spend_limit_exceeded",
        "organization_usage_limit_exceeded",
        "overloaded_error",
        "permission_error",
        "project_spend_limit_exceeded",
        "rate_limit_error",
        "rate_limit_exceeded",
        "request_too_large",
        "server_error",
        "subscription_sharing_usage_limit_exceeded",
        "timeout_error",
        "unsupported_parameter",
        "unsupported_value",
        "usage_limit_reached",
    ];
    const UNLISTED: &'static str = "unlisted";

    /// A known word or an HTTP status code as itself; any other string or
    /// number as `unlisted`; anything else, or nothing, as absent.
    pub(crate) fn from_json(value: &serde_json::Value) -> Option<Self> {
        let known = match value {
            serde_json::Value::String(text) => Self::KNOWN
                .iter()
                .find(|known| **known == text.as_str())
                .map(|known| (*known).to_owned()),
            serde_json::Value::Number(number) => number
                .as_u64()
                .filter(|code| (100..=599).contains(code))
                .map(|code| code.to_string()),
            _ => return None,
        };
        Some(Self(known.unwrap_or_else(|| Self::UNLISTED.to_owned())))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
pub(crate) fn parse_retry_after(raw: Option<&str>) -> Option<Duration> {
    parse_retry_after_at(raw, None)
}

pub(crate) fn parse_retry_after_at(
    raw: Option<&str>,
    reference_date: Option<&str>,
) -> Option<Duration> {
    let value = raw?.trim();
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        return value.parse::<u64>().ok().map(Duration::from_secs);
    }
    let target = parse_http_date(value)?;
    let origin = parse_http_date(reference_date?.trim())?;
    Some(Duration::from_secs(target.saturating_sub(origin)))
}

fn parse_fixed_digits<T: std::str::FromStr>(raw: &str, width: usize) -> Option<T> {
    if raw.len() != width || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    raw.parse::<T>().ok()
}

/// Parse an RFC 9110 IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`) into
/// seconds since the Unix epoch without ambient clocks or date crates.
fn parse_http_date(raw: &str) -> Option<u64> {
    let mut parts = raw.split(' ');
    let expected_weekday: u64 = match parts.next()? {
        "Sun," => 0,
        "Mon," => 1,
        "Tue," => 2,
        "Wed," => 3,
        "Thu," => 4,
        "Fri," => 5,
        "Sat," => 6,
        _ => return None,
    };
    let day: u32 = parse_fixed_digits(parts.next()?, 2)?;
    let month: u32 = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parse_fixed_digits(parts.next()?, 4)?;
    let time = parts.next()?;
    if parts.next()? != "GMT" || parts.next().is_some() {
        return None;
    }
    if !(1970..=9999).contains(&year) || !(1..=days_in_month(year, month)).contains(&day) {
        return None;
    }
    let mut hms = time.split(':');
    let hour: u64 = parse_fixed_digits(hms.next()?, 2)?;
    let minute: u64 = parse_fixed_digits(hms.next()?, 2)?;
    let second: u64 = parse_fixed_digits(hms.next()?, 2)?;
    if hms.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    // 1970-01-01 was Thursday (4). Reject mismatched weekday names.
    if (days + 4) % 7 != expected_weekday {
        return None;
    }
    days.checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second.min(59))
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> Option<u64> {
    let adjusted_year = year - i64::from(month <= 2);
    let era = adjusted_year.div_euclid(400);
    let yoe = adjusted_year.rem_euclid(400);
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    u64::try_from(era * 146_097 + doe - 719_468).ok()
}

pub(crate) fn failure(class: ProviderFailureClass, message: impl Into<String>) -> AttemptFragment {
    AttemptFragment::ProviderFailure {
        class,
        classification: None,
        diagnostic: None,
        message: message.into(),
        state: AdapterState::none(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cr_recovery_machine_codes_distinguish_credit_from_rate_limit() {
        let mut details = ErrorDetails {
            error_code: VendorCode::from_json(&serde_json::json!("insufficient_quota")),
            ..ErrorDetails::default()
        };
        assert_eq!(
            classify_error(429, None, &details),
            ProviderFailureClass::QuotaExceeded
        );
        details.error_code = VendorCode::from_json(&serde_json::json!("rate_limit_exceeded"));
        assert!(matches!(
            classify_error(429, None, &details),
            ProviderFailureClass::RateLimit { .. }
        ));
        details.error_code = VendorCode::from_json(&serde_json::json!("invalid_api_key"));
        assert_eq!(
            classify_error(429, None, &details),
            ProviderFailureClass::Authentication
        );
        details.error_code =
            VendorCode::from_json(&serde_json::json!("unknown private provider text"));
        assert!(matches!(
            classify_error(429, None, &details),
            ProviderFailureClass::RateLimit { .. }
        ));
        details.error_type = VendorCode::from_json(&serde_json::json!("billing_error"));
        assert_eq!(
            classify_error(403, None, &details),
            ProviderFailureClass::QuotaExceeded
        );
        assert!(matches!(
            classify_error(503, None, &details),
            ProviderFailureClass::ProviderInternal { .. }
        ));
    }

    #[test]
    fn scc_overflow_requires_exact_machine_code_not_diagnostic_text() {
        assert_eq!(
            context_classification(
                &serde_json::json!({"code":"context_length_exceeded","message":"private diagnostic"})
            ),
            Some(FailureClassification::ContextOverflow)
        );
        for value in [
            serde_json::json!({"message":"context_length_exceeded"}),
            serde_json::json!({"code":null}),
            serde_json::json!({"code":"invalid_request_error"}),
            serde_json::json!({"code":42}),
        ] {
            assert_eq!(context_classification(&value), None);
        }
    }

    #[test]
    fn gateway_size_refusals_respect_authentication_and_quota() {
        for key in ["code", "type"] {
            let error = serde_json::json!({(key):"request_too_large"});
            assert_eq!(
                context_classification(&error),
                Some(FailureClassification::ContextOverflow)
            );
        }
        let overflow = Some(FailureClassification::ContextOverflow);
        let class = classify_error(413, None, &ErrorDetails::default());
        assert_eq!(refusal_classification(413, &class, None), overflow);
        for code in ["invalid_api_key", "insufficient_quota"] {
            let details = ErrorDetails {
                error_code: VendorCode::from_json(&serde_json::json!(code)),
                ..ErrorDetails::default()
            };
            let class = classify_error(413, None, &details);
            assert_eq!(refusal_classification(413, &class, overflow), None);
        }
    }

    #[test]
    fn retry_after_parses_delta_seconds_and_http_dates() {
        assert_eq!(
            parse_retry_after_at(Some(" 45 "), None),
            Some(Duration::from_secs(45))
        );
        assert_eq!(
            parse_retry_after_at(
                Some("Thu, 26 Nov 2026 23:50:45 GMT"),
                Some("Thu, 26 Nov 2026 23:50:00 GMT"),
            ),
            Some(Duration::from_secs(45))
        );
        assert_eq!(
            parse_retry_after_at(
                Some("Thu, 26 Nov 2026 23:49:00 GMT"),
                Some("Thu, 26 Nov 2026 23:50:00 GMT"),
            ),
            Some(Duration::ZERO)
        );
        assert_eq!(
            parse_retry_after_at(Some("Thu, 26 Nov 2026 23:50:45 GMT"), None),
            None
        );
        assert_eq!(
            parse_retry_after_at(Some("not-a-date"), Some("Thu, 26 Nov 2026 23:50:00 GMT")),
            None
        );
        // Reject signed delta-seconds and malformed IMF-fixdates.
        for bad in [
            "+60",
            "-5",
            "",
            "60s",
            "Fri, 26 Nov 2026 23:50:45 GMT",
            "Thu, +26 Nov 2026 23:50:45 GMT",
            "Thu, 6 Nov 2026 23:50:45 GMT",
            "Thu, 26 Nov 2026 23:5:45 GMT",
            "Thu, 31 Feb 2026 23:50:45 GMT",
            "Thu,  26 Nov 2026 23:50:45 GMT",
            "Thu,\t26 Nov 2026 23:50:45 GMT",
        ] {
            assert_eq!(
                parse_retry_after_at(Some(bad), Some("Thu, 26 Nov 2026 23:50:00 GMT")),
                None,
                "invalid Retry-After should return None: {bad}"
            );
        }
    }
    #[tokio::test]
    async fn mixed_scalar_error_envelope_preserves_quota_and_size_precedence(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let _ = rustls::crypto::ring::default_provider().install_default();
        let cases = [
            (
                413u16,
                r#"{"error":"denied","code":"insufficient_quota"}"#,
                ProviderFailureClass::QuotaExceeded,
                Some(FailureClassification::UsageLimit { reset: None }),
            ),
            (
                413u16,
                r#"{"error":{"code":"request_too_large"},"code":"invalid_api_key"}"#,
                ProviderFailureClass::Authentication,
                None,
            ),
            (
                400u16,
                r#"{"error":"denied","code":"request_too_large"}"#,
                ProviderFailureClass::InvalidRequest,
                Some(FailureClassification::ContextOverflow),
            ),
        ];
        for (status, body, expected_class, expected_classification) in cases {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let reply = format!(
                "HTTP/1.1 {status} Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let server = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await?;
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                sock.write_all(reply.as_bytes()).await
            });
            let mut response = reqwest::Client::new()
                .get(format!("http://{addr}/v1/responses"))
                .send()
                .await?;
            let details = error_details(&mut response, OverflowRoute::Responses, None).await;
            let class = classify_error(status, None, &details);
            server.await??;
            assert_eq!(class, expected_class, "wrong class for {body}");
            assert_eq!(
                details.classification, expected_classification,
                "wrong classification for {body}"
            );
        }
        Ok(())
    }
}

/// The two overflow vocabularies' wire fixtures live beside this classifier.
#[cfg(test)]
#[path = "classify/compat_overflow.rs"]
mod compat_overflow;

#[cfg(test)]
#[path = "classify/anthropic_overflow.rs"]
mod anthropic_overflow;
