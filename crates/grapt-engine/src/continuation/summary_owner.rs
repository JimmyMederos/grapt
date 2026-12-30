use std::sync::Arc;

use grapt_store::artifact::{ArtifactStore, FilesystemArtifactStore};
use grapt_types::SessionId;

use crate::continuation::retained;
use grapt_provider::{AttemptFragment, TokenUsage};
use grapt_runtime::{AttemptOwner, DurableFact, Observation, OwnerError};
use grapt_store::event::compaction_call::{self, CallCoordinates, CallEnd, CallTarget};
use grapt_types::{
    ClockAuthority, CompactionId, EventId, EventVersion, IdAuthority, ModelId, ProviderId,
    StepNumber, UsageObservationPhase,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    ToolEffect,
    /// More than [`retained::MAX_COMPACTION_ITEMS`] compaction items.
    TooManyItems,
    TextBound,
}

pub struct SummaryOwner {
    gateway: grapt_session::inbox::InboxGateway,
    artifacts: Arc<FilesystemArtifactStore>,
    session: SessionId,
    ids: Arc<dyn IdAuthority + Send + Sync>,
    clock: Arc<dyn ClockAuthority + Send + Sync>,
    compaction: CompactionId,
    step: StepNumber,
    target: Option<Box<CallTarget>>,
    text: String,
    coordinates: Option<CallCoordinates>,
    /// The provider compaction states a compaction_trigger call returned, as
    /// retained, in order. Never displayed.
    compaction_states: Vec<String>,
    /// How many compaction items arrived, those past the bound included.
    compaction_items: usize,
    /// The call's provider-reported input and output tokens, at its end.
    tokens: Option<(Option<u64>, Option<u64>)>,
    /// Output items other than a compaction state (a reasoning item, a
    /// message), counted before normalization drops them, so a response that
    /// must be exactly one item can be refused (SC-CACHE-07).
    other_items: usize,
    /// Why this owner refused a fragment, independent of the displayed text.
    rejection: Option<Rejection>,
    /// Stop a malformed response that keeps emitting after rejection, while
    /// allowing its already-following usage and terminal fragments to settle.
    rejected_fragments: u16,
    drain_cutoff: bool,
    /// Set while an append's outcome is unknown: awaiting its answer, forever
    /// if its caller stopped waiting, and after an answer that cannot rule out
    /// a COMMIT. Every later call refuses: repeating that append could record
    /// the call twice.
    write_unknown: bool,
    /// Told of each sign that the provider is still at work.
    on_alive: Option<Box<dyn FnMut() + Send + Sync>>,
}

impl std::fmt::Debug for SummaryOwner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SummaryOwner")
            .field("session", &self.session)
            .field("compaction", &self.compaction)
            .field("step", &self.step)
            .field("rejection", &self.rejection)
            .field("write_unknown", &self.write_unknown)
            .finish_non_exhaustive()
    }
}

impl SummaryOwner {
    pub fn new(
        gateway: grapt_session::inbox::InboxGateway,
        artifacts: Arc<FilesystemArtifactStore>,
        session: SessionId,
        ids: Arc<dyn IdAuthority + Send + Sync>,
        clock: Arc<dyn ClockAuthority + Send + Sync>,
        compaction: CompactionId,
        step: StepNumber,
    ) -> Self {
        Self {
            gateway,
            artifacts,
            session,
            ids,
            clock,
            compaction,
            step,
            target: None,
            text: String::new(),
            coordinates: None,
            compaction_states: Vec::new(),
            compaction_items: 0,
            tokens: None,
            other_items: 0,
            rejection: None,
            rejected_fragments: 0,
            drain_cutoff: false,
            write_unknown: false,
            on_alive: None,
        }
    }

    /// Attach the summary call's provider and model so `session.compaction.call.started.1`
    /// records exact target provenance for downstream usage pricing.
    pub fn with_target(mut self, provider: ProviderId, model: ModelId) -> Self {
        self.target = Some(Box::new(CallTarget { provider, model }));
        self
    }

    /// Call `on_alive` at every provider keep-alive and piece of output. The
    /// summary itself is never shown, so nothing else tells a waiting client
    /// that the call is getting anywhere.
    pub fn with_liveness(mut self, on_alive: Box<dyn FnMut() + Send + Sync>) -> Self {
        self.on_alive = Some(on_alive);
        self
    }

    fn alive(&mut self) {
        if let Some(on_alive) = &mut self.on_alive {
            on_alive();
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn rejection(&self) -> Option<Rejection> {
        self.rejection
    }

    /// Only the deliberate drain cutoff may turn an owner refusal into a
    /// response rejection. Any subsequent commit clears this evidence.
    pub fn drain_bound_exceeded(&self) -> bool {
        self.drain_cutoff && !self.write_unknown
    }

    pub fn compaction_states(&self) -> &[String] {
        &self.compaction_states
    }

    pub fn compaction_items(&self) -> usize {
        self.compaction_items
    }

    pub fn other_items(&self) -> usize {
        self.other_items
    }

    pub fn tokens(&self) -> Option<(Option<u64>, Option<u64>)> {
        self.tokens
    }

    fn reject(&mut self, rejection: Rejection) {
        self.rejection.get_or_insert(rejection);
    }

    pub fn rejection_reason(&self) -> &'static str {
        match self.rejection {
            Some(Rejection::ToolEffect) => "tool call",
            Some(Rejection::TooManyItems) => "too many items",
            Some(Rejection::TextBound) | None => "rejected",
        }
    }

    async fn append(
        &mut self,
        kind: &'static str,
        data: serde_json::Value,
    ) -> Result<(), OwnerError> {
        let id: EventId = format!("evt_{}", self.ids.mint().as_str())
            .parse()
            .map_err(|error| OwnerError {
                reason: format!("summary event identity: {error}"),
            })?;
        let version = EventVersion::new(1).ok_or_else(|| OwnerError {
            reason: "summary event version invalid".to_owned(),
        })?;
        let session = self.session.clone();
        let created_ms = self.clock.now().as_millis();
        self.write_unknown = true;
        let answer = self
            .gateway
            .exclusive(move |inbox| {
                let aggregate = grapt_store::AggregateId::Session(session);
                let writer = inbox
                    .store()
                    .fencing_token(&aggregate)
                    .map_err(owner_error)?;
                let (_, notices) = inbox
                    .store_mut()
                    .append(
                        grapt_store::AppendInput {
                            id: &id,
                            aggregate,
                            writer,
                            kind_name: kind,
                            version,
                            created_ms,
                            data: &data,
                        },
                        &mut [],
                    )
                    .map_err(owner_error)?;
                notices.discard();
                Ok(())
            })
            .await;
        match answer {
            Ok(appended) => {
                self.write_unknown = false;
                appended
            }
            Err(error) => {
                self.write_unknown = !error.nothing_committed();
                Err(owner_error(error))
            }
        }
    }

    async fn usage(
        &mut self,
        usage: &TokenUsage,
        phase: UsageObservationPhase,
    ) -> Result<(), OwnerError> {
        let coordinates = self.coordinates.as_ref().ok_or_else(|| OwnerError {
            reason: "summary usage precedes its attempt".to_owned(),
        })?;
        let fact = grapt_store::event::session_message::UsageObservedFact::new(
            coordinates.attempt.clone(),
            grapt_types::AttemptUsage::observed(
                usage.input_total().clone(),
                usage.input_fresh().clone(),
                usage.output().clone(),
                usage.reasoning().clone(),
                usage.cache_read().clone(),
                usage.cache_write().clone(),
                usage.total().clone(),
                phase,
            )
            .with_cache_write_breakdown(
                usage.cache_write_5m().clone(),
                usage.cache_write_1h().clone(),
            ),
        );
        // The established normalized usage codec preserves absent versus zero,
        // phases and derivation provenance. This kind is outside assistant history.
        self.append(
            "session.compaction.call.usage",
            grapt_store::event::session_message::encode_observed(&fact),
        )
        .await
    }

    async fn end(&mut self, outcome: CallEnd) -> Result<(), OwnerError> {
        let coordinates = self.coordinates.as_ref().ok_or_else(|| OwnerError {
            reason: "summary terminal precedes its attempt".to_owned(),
        })?;
        let ended = compaction_call::encode_ended(coordinates, outcome);
        self.append("session.compaction.call.ended", ended).await
    }

    /// Folds one streamed fragment into the summary, draining a rejected
    /// response without retaining its content.
    async fn fragment(&mut self, fragment: Box<AttemptFragment>) -> Result<(), OwnerError> {
        if let AttemptFragment::TextDelta { text, .. }
        | AttemptFragment::ReasoningDelta { text, .. }
        | AttemptFragment::ToolInputDelta { text, .. } = &*fragment
        {
            if !text.is_empty() {
                self.alive();
            }
        }
        if compaction_state(&fragment).is_some() {
            self.compaction_items = self.compaction_items.saturating_add(1);
        }
        if self.rejection.is_some()
            && !matches!(
                &*fragment,
                AttemptFragment::Usage { .. } | AttemptFragment::ProviderTerminal { .. }
            )
        {
            self.rejected_fragments = self.rejected_fragments.saturating_add(1);
            if self.rejected_fragments > 64 {
                self.drain_cutoff = true;
                return Err(owner_error(
                    "rejected summary exceeded its 64-fragment drain bound",
                ));
            }
            return Ok(());
        }
        match *fragment {
            AttemptFragment::TextDelta { text, .. } => {
                if self.text.len().saturating_add(text.len()) > retained::MAX_SUMMARY_BYTES as usize
                {
                    self.reject(Rejection::TextBound);
                    return Ok(());
                }
                self.text.push_str(&text);
                Ok(())
            }
            AttemptFragment::ReasoningClosed { state, .. } => {
                if let Some(text) = compaction_text(&state) {
                    if self.compaction_states.len() >= retained::MAX_COMPACTION_ITEMS {
                        self.reject(Rejection::TooManyItems);
                        return Ok(());
                    }
                    self.compaction_states.push(text.to_owned());
                } else {
                    self.other_items = self.other_items.saturating_add(1);
                }
                Ok(())
            }
            AttemptFragment::TextClosed { .. } => {
                self.other_items = self.other_items.saturating_add(1);
                Ok(())
            }
            AttemptFragment::Usage { usage } => {
                self.usage(&usage, UsageObservationPhase::DuringStream)
                    .await
            }
            AttemptFragment::ProviderTerminal {
                usage: Some(usage), ..
            } => {
                self.tokens = Some((usage.input_total().value(), usage.output().value()));
                self.usage(&usage, UsageObservationPhase::Terminal).await
            }
            AttemptFragment::ToolInputOpened { .. }
            | AttemptFragment::ToolInputDelta { .. }
            | AttemptFragment::ToolInputClosed { .. }
            | AttemptFragment::ToolInputInvalid { .. }
            | AttemptFragment::ToolCalled { .. }
            | AttemptFragment::HostedToolResult { .. }
            | AttemptFragment::HostedToolFailed { .. } => {
                self.reject(Rejection::ToolEffect);
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

/// The provider compaction `fragment` closes, if it closes one.
fn compaction_state(fragment: &AttemptFragment) -> Option<&str> {
    match fragment {
        AttemptFragment::ReasoningClosed { state, .. } => compaction_text(state),
        _ => None,
    }
}

fn compaction_text(state: &grapt_provider::AdapterState) -> Option<&str> {
    state
        .capture_bytes()
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .filter(|text| text.contains("\"openai-compaction-v1\""))
}

fn owner_error(error: impl std::fmt::Display) -> OwnerError {
    OwnerError {
        reason: error.to_string(),
    }
}

impl AttemptOwner for SummaryOwner {
    fn capture_hosted_output(
        &mut self,
        text: &str,
    ) -> Result<grapt_types::ToolTerminalArtifact, OwnerError> {
        self.reject(Rejection::ToolEffect);
        let bound = grapt_store::artifact::CaptureBound::new(retained::MAX_SUMMARY_BYTES, 4096)
            .ok_or_else(|| owner_error("summary hosted output bound invalid"))?;
        let captured = self
            .artifacts
            .capture(
                text.as_bytes(),
                bound,
                grapt_store::artifact::ArtifactKind::CapturedOutput,
                grapt_store::artifact::Sensitivity::SecretBearing,
            )
            .map_err(owner_error)?;
        grapt_types::ToolTerminalArtifact::new(captured.reference().clone(), captured.disposition())
            .ok_or_else(|| owner_error("summary hosted output disposition disagrees"))
    }

    async fn commit(&mut self, fact: DurableFact) -> Result<(), OwnerError> {
        self.drain_cutoff = false;
        if self.write_unknown {
            return Err(owner_error(
                "summary call has an append whose outcome is unknown",
            ));
        }
        match fact {
            DurableFact::AttemptStarted { attempt } => {
                if self.coordinates.is_some() {
                    return Err(owner_error("summary attempt opened twice"));
                }
                let coordinates = CallCoordinates {
                    compaction: self.compaction.clone(),
                    attempt,
                    step: self.step,
                };
                self.append(
                    "session.compaction.call.started",
                    compaction_call::encode_started_with_target(
                        &coordinates,
                        self.target.as_deref(),
                    ),
                )
                .await?;
                self.coordinates = Some(coordinates);
                Ok(())
            }
            DurableFact::Fragment { fragment } => self.fragment(fragment).await,
            DurableFact::AttemptEnded { .. } => {
                self.end(if self.rejection.is_some() {
                    CallEnd::Failed
                } else {
                    CallEnd::Completed
                })
                .await
            }
            DurableFact::AttemptFailed { failure } => {
                let outcome = if matches!(
                    failure.reason(),
                    grapt_types::AttemptTerminalReason::Interrupted { .. }
                ) {
                    CallEnd::Cancelled
                } else {
                    CallEnd::Failed
                };
                self.end(outcome).await
            }
            // NoSummaryTools exposes no effect executor. Its local refusal can
            // settle while the rejected provider response drains its usage.
            DurableFact::ToolTerminal { .. } if self.rejection.is_some() => Ok(()),
            DurableFact::NestedToolCalled { .. }
            | DurableFact::ToolTerminal { .. }
            | DurableFact::StepEnded { .. }
            | DurableFact::StepFailed { .. } => Err(owner_error(
                "summary operation cannot settle tools or a coding Step",
            )),
        }
    }

    fn notify(&mut self, _: &DurableFact) {}
    fn observe(&mut self, observation: Observation) {
        if matches!(observation, Observation::ProviderHeartbeat) {
            self.alive();
        }
    }
}
