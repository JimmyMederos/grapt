//! The one provider stream, driving one route decoder.
//!
//! Every route family in this crate reads its bytes through this type. What
//! differs between them is [`RouteDecoder`] — what a decoded payload means —
//! and nothing else.
//!
//! # What is shared, and why it must be
//!
//! Reading a chunk, feeding the bounded SSE decoder, deciding that EOF without
//! a terminal is a transport failure, deciding that an outstanding UTF-8 tail
//! at EOF is `InvalidProviderOutput` rather than truncation, releasing the
//! capacity slot on every terminal path, and closing open blocks before a
//! failure — none of that is protocol. The Codex route's history records that
//! each of those was got wrong once and fixed once. Four
//! copies would be four chances to reintroduce any of them, and the three new
//! routes have no independent evidence that would catch a regression.
//!
//! # Cancellation
//!
//! Dropping the stream drops the response, the socket and the capacity slot
//! with it. The adapter starts no task, so there is nothing to join and nothing
//! can outlive the attempt supervisor's token. Terminal release is explicit
//! rather than deferred to that drop: a finished stream frees its slot
//! when it finishes, not when the caller happens to let go of it.

use crate::classify::failure;
use crate::decode_sink::BlockState;
use crate::decode_sink::{DecodeSink, ToolAccumulations};
use crate::fragment::{AttemptFragment, ProviderFailureClass};
use crate::transport::capture::{CaptureOutcome, CaptureTap};
use crate::transport::client_pool::ConnectionLeaseGuard;
use crate::transport::framing::{FrameItem, Framing};
use crate::transport::slot::AttemptSlot;

/// Which route's meaning to apply to a decoded payload.
///
/// Enum dispatch rather than a boxed trait object: the contract forbids
/// "service/layer graph" and fiber-shaped abstraction, the set of routes is
/// closed and known at compile time, and an exhaustive `match` is what makes
/// adding a family a compile error at every place that must handle it.
#[derive(Debug)]
pub(crate) enum RouteDecoder {
    Gemini(Box<crate::gemini::Decoder>),
    Cohere(Box<crate::cohere::Decoder>),
    /// The OpenAI Responses wire shape, used by both the public Responses API
    /// and the ChatGPT/Codex backend. One decoder, because it is genuinely one
    /// protocol — the families differ in endpoint, headers and request field
    /// set, all of which are settled before a byte is decoded.
    /// Boxed: `ResponsesDecoder` is zero-sized and `AnthropicDecoder` carries a
    /// map and three retained fields, so an unboxed enum would make every
    /// Responses stream pay Anthropic's footprint.
    Responses(Box<crate::routes::responses::ResponsesDecoder>),
    /// Anthropic Messages.
    Anthropic(Box<crate::routes::anthropic::AnthropicDecoder>),
    /// OpenAI-compatible chat completions, including Grok.
    Compatible(Box<crate::routes::compat::CompatibleDecoder>),
    Bedrock(Box<crate::routes::bedrock::BedrockDecoder>),
}

impl RouteDecoder {
    fn decode(&mut self, payload: &str, sink: &mut DecodeSink<'_>) {
        match self {
            Self::Anthropic(decoder) => decoder.decode(payload, sink),
            Self::Responses(decoder) => decoder.decode(payload, sink),
            Self::Compatible(decoder) => decoder.decode(payload, sink),
            Self::Bedrock(decoder) => decoder.decode(payload, sink),
            Self::Gemini(decoder) => decoder.decode(payload, sink),
            Self::Cohere(decoder) => decoder.decode(payload, sink),
        }
    }

    /// Record that this response answers an Anthropic request in its ordinary
    /// form, so its signed thinking is replayed under that form.
    pub(crate) fn with_ordinary_instructions(self) -> Self {
        match self {
            Self::Anthropic(decoder) => Self::Anthropic(Box::new(
                decoder.instruction_mode(crate::AnthropicInstructionMode::SystemPrefix),
            )),
            other @ (Self::Responses(_)
            | Self::Compatible(_)
            | Self::Bedrock(_)
            | Self::Gemini(_)
            | Self::Cohere(_)) => other,
        }
    }

    fn usage_paths(&self) -> &'static [&'static str] {
        match self {
            Self::Responses(_) => &["/response/usage"],
            Self::Anthropic(_) => &["/message/usage", "/usage"],
            Self::Compatible(_) => &["/usage"],
            Self::Bedrock(_) => &["/metadata/usage"],
            Self::Gemini(_) => &["/usageMetadata"],
            Self::Cohere(_) => &["/delta/usage"],
        }
    }

    // Compatible holds finish_reason for trailing usage. Gemini flushes only at EOF.
    fn settles_on_done(&self) -> bool {
        matches!(self, Self::Compatible(_))
    }

    fn finish(&mut self, sink: &mut DecodeSink<'_>) {
        match self {
            Self::Responses(_) | Self::Anthropic(_) | Self::Bedrock(_) | Self::Cohere(_) => {}
            Self::Compatible(decoder) => decoder.finish(sink),
            Self::Gemini(decoder) => decoder.finish(sink),
        }
    }
}

/// The first usage a provider reports of one attempt, for whoever must know
/// it before the answer ends. Some report the prompt's as the answer begins.
#[derive(Debug, Clone, Default)]
pub struct ReportedUsage(std::sync::Arc<std::sync::OnceLock<crate::TokenUsage>>);

impl ReportedUsage {
    pub fn get(&self) -> Option<&crate::TokenUsage> {
        self.0.get()
    }

    fn report(&self, usage: Option<&crate::TokenUsage>) {
        if let Some(usage) = usage {
            self.0.get_or_init(|| usage.clone());
        }
    }
}

/// One provider stream for one PhysicalAttempt.
#[derive(Debug)]
pub struct ProviderStream {
    response: Option<reqwest::Response>,
    http_status: u16,
    framing: Framing,
    blocks: BlockState,
    tools: ToolAccumulations,
    pending: std::collections::VecDeque<AttemptFragment>,
    route: RouteDecoder,
    finished: bool,
    redactor: super::terminal_detail::ErrorRedactor,
    error_detail: Option<crate::ProviderErrorDetail>,
    unmodeled_events: u32,
    reported_usage: Option<crate::TokenUsage>,
    first_usage: ReportedUsage,
    usage_warning: Option<grapt_types::failure_diagnostic::UsageDiagnostic>,
    /// Set only by the sink's invalid-usage path: an invalid usage drops its
    /// leaves at the terminal, while a non-fatal warning preserves them.
    usage_invalid: bool,
    /// Evicts this attempt's pooled client generation if the stream hits a
    /// transport/framing fault or is dropped before reaching a clean terminal.
    /// Declared before `slot` so dropping a cancelled stream evicts the failed
    /// pool generation before releasing capacity to waiting attempts.
    connection_guard: Option<ConnectionLeaseGuard>,
    slot: Option<AttemptSlot>,
    /// This attempt's capture tap, if the deployment configured an exchange
    /// and it accepted this attempt.
    ///
    /// `Option`, because capture is a deployment decision and an attempt
    /// without one must behave identically. Settlement is the tap's own `Drop`
    /// obligation, so a stream dropped mid-flight settles Incomplete without
    /// this type doing anything.
    capture: Option<CaptureTap>,
    timing: Option<crate::transport::dispatch::DispatchTiming>,
}

impl ProviderStream {
    pub(super) fn new(
        response: reqwest::Response,
        route: RouteDecoder,
        slot: AttemptSlot,
        capture: Option<CaptureTap>,
        timing: Option<crate::transport::dispatch::DispatchTiming>,
        connection_guard: ConnectionLeaseGuard,
    ) -> Self {
        let http_status = response.status().as_u16();
        let mut pending = std::collections::VecDeque::new();
        pending.push_back(AttemptFragment::AttemptOpened);
        Self {
            response: Some(response),
            http_status,
            framing: Framing::new(matches!(route, RouteDecoder::Bedrock(_))),
            blocks: BlockState::default(),
            tools: ToolAccumulations::default(),
            pending,
            route,
            finished: false,
            redactor: super::terminal_detail::ErrorRedactor::new(None),
            error_detail: None,
            unmodeled_events: 0,
            reported_usage: None,
            first_usage: ReportedUsage::default(),
            usage_warning: None,
            usage_invalid: false,
            slot: Some(slot),
            capture,
            timing,
            connection_guard: Some(connection_guard),
        }
    }

    pub(crate) fn redacting(mut self, lease: Option<crate::credential::CredentialLease>) -> Self {
        self.redactor = super::terminal_detail::ErrorRedactor::new(lease);
        self
    }

    pub fn take_error_detail(&mut self) -> Option<crate::ProviderErrorDetail> {
        self.error_detail.take()
    }

    fn diagnose_terminal(&mut self, from: usize, payload: Option<&str>) {
        if !self
            .pending
            .iter()
            .skip(from)
            .any(AttemptFragment::is_terminal)
        {
            return;
        }
        let failed = self.pending.iter().skip(from).any(|fragment| {
            matches!(
                fragment,
                AttemptFragment::ProviderFailure { .. }
                    | AttemptFragment::ProviderTerminal {
                        finish: crate::FinishReason::ContentFilter,
                        ..
                    }
            )
        });
        // Only a frame that spells the type out, or could hide it behind an
        // escape, is worth parsing again.
        let incomplete = || {
            payload
                .filter(|frame| frame.contains("\"response.incomplete\"") || frame.contains("\\u"))
                .and_then(|frame| serde_json::from_str::<serde_json::Value>(frame).ok())
                .is_some_and(|frame| frame["type"] == "response.incomplete")
        };
        if failed || incomplete() {
            self.error_detail = Some(self.redactor.detail(self.http_status, payload));
        }
        for fragment in self.pending.iter_mut().skip(from) {
            if let AttemptFragment::ProviderFailure { message, .. } = fragment {
                if let Some(rest) = message.strip_prefix("Bedrock returned a stream exception (") {
                    if let Some((kind, suffix)) = rest.split_once(')') {
                        if let Some(body) = suffix.strip_prefix(": ") {
                            let redacted = self.redactor.text(body);
                            *message =
                                format!("Bedrock returned a stream exception ({kind}): {redacted}");
                        }
                        continue;
                    }
                }
                *message = self.redactor.text(message);
            }
        }
    }

    /// Hand the raw chunk to capture, before any decoding.
    ///
    /// The bytes the socket produced, not the bytes this crate managed to
    /// parse: a capture taken after normalization could not explain a
    /// normalization failure, which is the case it is most needed for.
    fn capture_chunk(&mut self, bytes: &[u8]) {
        if let Some(capture) = self.capture.as_mut() {
            capture.chunk(bytes);
        }
    }

    /// Settle capture, exactly once.
    ///
    /// Taking the tap relinquishes its sender immediately, so a saturated feed
    /// observes disconnection even while this settled stream object stays
    /// alive. Drop remains the backstop for paths that never reach settlement —
    /// cancellation above all.
    fn capture_finish(&mut self, outcome: CaptureOutcome) {
        if let Some(mut capture) = self.capture.take() {
            capture.settle(outcome);
        }
    }

    /// How many events this adapter did not model.
    ///
    /// A diagnostic, not a durable fact, per the contract's "Unknown transport
    /// frames become diagnostics".
    pub fn unmodeled_events(&self) -> u32 {
        self.unmodeled_events
    }

    pub(crate) fn report_usage_to(&mut self, first: ReportedUsage) {
        self.first_usage = first;
    }

    /// Whether the provider has reported any output for this attempt.
    pub(crate) fn generation_started(&self) -> bool {
        self.blocks.generated
    }

    /// The next fragment, or `None` once the stream is over.
    pub async fn next_fragment(&mut self) -> Option<AttemptFragment> {
        self.next_fragment_observing(None).await
    }

    pub(crate) async fn next_fragment_observing(
        &mut self,
        activity: Option<&crate::ProviderActivityObserver>,
    ) -> Option<AttemptFragment> {
        loop {
            if let Some(fragment) = self.pending.pop_front() {
                return Some(fragment);
            }
            if self.finished {
                return None;
            }
            let Some(response) = self.response.as_mut() else {
                self.finished = true;
                return None;
            };
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    let heard = self.feed_chunk(&chunk);
                    if let (Some(activity), Some(heard)) = (activity, heard) {
                        activity(heard);
                    }
                }
                Ok(None) => {
                    // EOF. An outstanding partial code point is its own typed
                    // refusal, distinct from the ordinary "ended without a
                    // terminal event" transport failure — a truncated character
                    // and a truncated stream are different facts.
                    match self.framing.finish() {
                        Ok(payloads) => {
                            // A frame only end-of-stream could resolve is
                            // decoded before the stream is called truncated.
                            self.consume(payloads);
                            // Let the route flush a terminal it was holding for
                            // exactly this moment, BEFORE the stream calls
                            // itself truncated.
                            self.finish_route();
                            if !self.finished {
                                self.finish_with(failure(
                                    ProviderFailureClass::Transport,
                                    "the provider stream ended without a terminal event",
                                ));
                            }
                        }
                        Err(error) => self.finish_with(failure(
                            ProviderFailureClass::InvalidProviderOutput,
                            error,
                        )),
                    }
                }
                Err(_error) => {
                    // Every read fault is a transport fault. A stalled — as
                    // opposed to broken — stream is not observed here at all:
                    // the `StepPolicy` silence windows own it. The reqwest
                    // error is not rendered into the message; it can carry the
                    // request URL.
                    self.finish_with(failure(
                        ProviderFailureClass::Transport,
                        "the provider stream read failed",
                    ));
                }
            }
        }
    }

    /// The exact socket read enters one shared framing/route path. Keeping
    /// this separate lets chunk-boundary witnesses drive that same path.
    /// Returns what the chunk shows of a provider still at work: nothing for
    /// silence, a comment that is no keep-alive, half a frame, or an ending.
    fn feed_chunk(&mut self, chunk: &[u8]) -> Option<crate::ProviderActivity> {
        if !chunk.is_empty() {
            if let Some(timing) = self.timing.as_mut() {
                timing.first_stream_byte();
            }
        }
        self.capture_chunk(chunk);
        let mut items = Vec::new();
        let result = self.framing.feed(chunk, &mut items);
        if self.framing.take_heartbeat() {
            self.blocks.heard = Some(crate::ProviderActivity::Heartbeat);
        }
        self.consume(items);
        if let Err(error) = result {
            self.finish_with(failure(ProviderFailureClass::InvalidProviderOutput, error));
        }
        self.blocks.heard.take().filter(|_| !self.finished)
    }

    fn consume(&mut self, items: Vec<FrameItem>) {
        for item in items {
            if self.finished {
                break;
            }
            match item {
                FrameItem::Payload(data) => self.decode(&data),
                FrameItem::Done => {
                    if self.route.settles_on_done() {
                        self.finish_route();
                    }
                }
            }
        }
    }

    /// Hand one payload to the route, then observe whether it terminated.
    ///
    /// The terminal latch lives in the sink, so a route cannot emit two; this
    /// is where the stream learns the latch closed and stops reading.
    fn decode(&mut self, payload: &str) {
        if self.finished {
            return;
        }
        let warned = self.usage_warning.is_some();
        let pending = self.pending.len();
        let mut terminated = false;
        let mut sink = DecodeSink::new(
            &mut self.blocks,
            &mut self.pending,
            &mut self.tools,
            &mut self.unmodeled_events,
            &mut terminated,
            &mut self.reported_usage,
            &mut self.usage_warning,
            &mut self.usage_invalid,
        );
        self.route.decode(payload, &mut sink);
        if !warned {
            if let Some(warning) = self.usage_warning {
                grapt_types::diagnostics::report(format!(
                    "provider usage warning: {} is {}; response preserved",
                    warning.field_word(),
                    warning.issue.word()
                ));
                if let Some(timing) = &mut self.timing {
                    timing.usage_warning(
                        warning,
                        self.redactor
                            .usage_detail(payload, self.route.usage_paths()),
                    );
                }
            }
        }

        self.first_usage.report(self.reported_usage.as_ref());
        self.diagnose_terminal(pending, Some(payload));
        self.observe_capacity(pending);
        // Raw SSE bytes, comments and unknown events cannot keep a wedged
        // holder alive. Only what the model produced advances the queue.
        let working = self.blocks.heard == Some(crate::ProviderActivity::Working);
        if working || self.pending.len() > pending {
            if let Some(slot) = &self.slot {
                slot.progress();
            }
        }
        self.observe_usage(pending);
        if terminated {
            self.finished = true;
            if let Some(mut guard) = self.connection_guard.take() {
                guard.disarm();
            }
            self.response = None;
            // A terminal frees capacity here, not when the caller
            // eventually drops the object.
            self.slot = None;
            self.timing = None;
            self.redactor = super::terminal_detail::ErrorRedactor::new(None);
            self.capture_finish(CaptureOutcome::Terminal);
        }
    }

    fn observe_capacity(&self, pending: usize) {
        let Some(slot) = &self.slot else {
            return;
        };
        let mut failed = false;
        for fragment in self.pending.iter().skip(pending) {
            if let AttemptFragment::ProviderFailure { class, .. } = fragment {
                failed = true;
                if let crate::ProviderFailureClass::RateLimit { retry_after } = class {
                    slot.rate_limited(*retry_after);
                }
            }
        }
        if !failed
            && self
                .pending
                .iter()
                .skip(pending)
                .any(|fragment| matches!(fragment, AttemptFragment::ProviderTerminal { .. }))
        {
            slot.successful();
        }
    }

    /// Give the route its end-of-stream hook, then observe the latch exactly
    /// as `decode` does.
    fn finish_route(&mut self) {
        if self.finished {
            return;
        }
        let pending = self.pending.len();
        let mut terminated = false;
        {
            let mut sink = DecodeSink::new(
                &mut self.blocks,
                &mut self.pending,
                &mut self.tools,
                &mut self.unmodeled_events,
                &mut terminated,
                &mut self.reported_usage,
                &mut self.usage_warning,
                &mut self.usage_invalid,
            );
            self.route.finish(&mut sink);
        }
        self.diagnose_terminal(pending, None);
        self.observe_capacity(pending);
        self.observe_usage(pending);
        if terminated {
            self.finished = true;
            if let Some(mut guard) = self.connection_guard.take() {
                guard.disarm();
            }
            self.response = None;
            self.slot = None;
            self.timing = None;
            self.redactor = super::terminal_detail::ErrorRedactor::new(None);
            self.capture_finish(CaptureOutcome::Terminal);
        }
    }

    fn observe_usage(&mut self, from: usize) {
        if let Some(timing) = &mut self.timing {
            for fragment in self.pending.iter().skip(from) {
                timing.observe(fragment);
            }
        }
    }

    /// A failure the transport itself decided, rather than one the route
    /// decoded. Closes open blocks and refuses dangling tool inputs first, for
    /// the same reason the sink's terminals do.
    fn finish_with(&mut self, fragment: AttemptFragment) {
        if self.finished {
            return;
        }
        let pending = self.pending.len();
        let mut terminated = false;
        {
            let mut sink = DecodeSink::new(
                &mut self.blocks,
                &mut self.pending,
                &mut self.tools,
                &mut self.unmodeled_events,
                &mut terminated,
                &mut self.reported_usage,
                &mut self.usage_warning,
                &mut self.usage_invalid,
            );
            sink.close_before_failure(&fragment);
        }
        self.observe_usage(pending);
        if let Some(timing) = &mut self.timing {
            timing.observe(&fragment);
        }
        self.pending.push_back(fragment);
        self.diagnose_terminal(pending, None);
        self.finished = true;
        // Drop the armed guard now so a retry does not wait for the caller to
        // drop this stream before opening a fresh connection.
        self.connection_guard = None;
        self.response = None;
        self.slot = None;
        self.timing = None;
        self.redactor = super::terminal_detail::ErrorRedactor::new(None);
        // Incomplete: the bytes captured so far are not a whole response, and a
        // capture consumer must be able to tell that from a clean terminal.
        self.capture_finish(CaptureOutcome::Incomplete);
    }
}

#[cfg(test)]
#[path = "sse/coalesce_adapter.rs"]
mod coalesce_adapter;

#[cfg(test)]
mod activity_tests;
