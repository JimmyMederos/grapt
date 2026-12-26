//! Select a bounded prefix at an assistant-message boundary, retaining its suffix.

mod prefix_step;
mod preparation_error;
mod quote;

pub use prefix_step::step_down as step_down_preserved_prefix;
pub use preparation_error::{NoProgress, PreparationError};
#[cfg(feature = "testkit")]
pub use quote::{
    summary_prompt, warm_summary_prompt, HISTORY_CLOSES, HISTORY_OPENS, SUMMARY_TEMPLATE,
};
#[cfg(all(test, not(feature = "testkit")))]
pub(crate) use quote::{
    summary_prompt, warm_summary_prompt, HISTORY_CLOSES, HISTORY_OPENS, SUMMARY_TEMPLATE,
};
pub use quote::{warm_task_item, Quote, SUMMARY_INSTRUCTION};

use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
use grapt_session::inbox::{ExposedStore, Inbox};
use grapt_session::SessionHistoryStore;
use grapt_types::{CompactionId, ContextEpoch, EventId, EventSeq, MessageId, SessionId};

use super::admission::{self, DiagnosisSlot, PlannedCoverage};
use super::context_error::ContextError;
use super::prefix_preservation::{PrefixPlanError, PreservedPrefixPlan};
use super::recent::{self, RecentPreparationError};
use super::recovery_reference::{self, RecoveryReferenceError};
use super::request_context::{self, RequestContext, RequestContextConfig};
use super::retained::{self, RetainedError, Selection};
use super::retained_users::{self, RetainedUsersError};
use super::rows::{MAX_CONTEXT_BYTES, MAX_CONTEXT_ITEMS};
use super::shell_preview;
use super::structural::{self, StructuralReadError};
use super::tool_outputs::ToolOutputFormatHost;
use super::working_set;

use quote::{retained_bytes, CutChoice};

/// Reusable seed for recomputing [`SummaryPreparation::protected_minimum`]
/// whenever `preserved_prefix_until` steps down or drops to `None`.
#[derive(Debug, Default, Clone)]
pub struct ProtectedMinimumSeed {
    pub first_user: Option<(u64, CodexInputItem)>,
    pub live_tail: Vec<CodexInputItem>,
}

#[derive(Debug)]
pub struct SummaryPreparation {
    pub text: String,
    pub selection: Selection,
    /// Verbatim durable leading prefix `[0..preserved_prefix_until)` kept ahead
    /// of the boundary delta and summary to preserve wire-level KV-cache reuse.
    pub preserved_prefix: Vec<CodexInputItem>,
    /// Ordered candidate boundaries for pre-commit shortening/drop fallback.
    pub preserved_plan: PreservedPrefixPlan,
    /// The deterministic facts the rebuilt request will carry for this cut
    /// (covering `[preserved_prefix_until..from)`).
    pub prefix: Vec<CodexInputItem>,
    /// Index of the generated settled-tool ledger inside `prefix`, if present.
    pub tool_ledger_index: Option<usize>,
    pub retained: Vec<CodexInputItem>,
    /// Strictly mandatory protected minimum history items for unfittability
    /// probing: governing objective (if any before current), current input,
    /// and live current-turn tool exchanges/replays — excluding optional
    /// working-set exchanges, secondary retained users, ledger, reference,
    /// summary, and pending mail.
    pub protected_minimum: Vec<CodexInputItem>,
    /// Reusable seed for recomputing [`Self::protected_minimum`] on step-down.
    pub protected_minimum_seed: ProtectedMinimumSeed,
    pub recent: Vec<u16>,
    pub previous_generation: Option<EventId>,
    pub source_epoch: ContextEpoch,
    pub removed_bytes: usize,
    /// Total removable bytes at `selection.from` without any preserved prefix,
    /// used when stepping down `preserved_prefix_until` before commit.
    pub base_removed_bytes: usize,
    pub retained_bytes: usize,
    /// The quoted rows, kept so a smaller budget re-quotes them without
    /// reading the history again. `None` where there is no text to quote.
    pub quote: Option<Quote>,
    /// The history this compaction replaces, as the request carries it now:
    /// the prior compaction's retained prefix and summary or provider items,
    /// and every row since. Empty where it was not read.
    pub replaced: Vec<CodexInputItem>,
}

/// What a compaction's summary will stand in for, which decides its cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    /// Grapt's own summary: the newest cut whose prefix that summary can carry.
    Text,
    /// A provider's item, which stands in for the whole request it
    /// compacted: the newest cut past the prior compaction's, whatever Grapt's
    /// own summary of that prefix would cost.
    Provider,
}

/// Parameters for one summary preparation pass.
#[derive(Debug, Clone, Copy)]
pub struct PrepareSummaryRequest<'a> {
    pub prompt: &'a str,
    pub compaction: &'a CompactionId,
    pub history_bytes: u64,
    pub coverage: Coverage,
}

/// What a request planned now can carry: the Session's newest durable
/// row, read before the plan reads its history, and the first input
/// promoted after this one, where the request's own context stops.
pub fn planned_coverage<S: ExposedStore>(
    inbox: &Inbox<S>,
    session: &SessionId,
    input: &MessageId,
) -> Result<Option<PlannedCoverage>, CoverageReadError> {
    let head = grapt_store::session_event_queries::bounds::head(inbox.store(), session)?;
    let Some(head) = head else {
        return Ok(None);
    };
    let current = inbox.promoted_input(session, input)?;
    let ceiling = grapt_store::session_event_queries::bounds::promoted_after(
        inbox.store(),
        session,
        EventSeq::new(current.seq),
    )?;
    Ok(Some(PlannedCoverage {
        head: head.value(),
        ceiling: ceiling.map(EventSeq::value),
    }))
}

pub fn prepare_at<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    coverage_slot: Option<&DiagnosisSlot>,
    host: &dyn ToolOutputFormatHost,
    inbox: &Inbox<S>,
    request: PrepareSummaryRequest<'_>,
) -> Result<SummaryPreparation, PreparationError> {
    let PrepareSummaryRequest {
        prompt,
        compaction,
        history_bytes,
        coverage,
    } = request;
    // The caller sizes the bytes to the window: one per token until
    // provider usage calibrates the charge. It does not lower the
    // advertised normal coding context.
    let budget = usize::try_from(history_bytes)
        .ok()
        .map(|budget| budget.min(MAX_CONTEXT_BYTES))
        .filter(|budget| *budget > SUMMARY_INSTRUCTION.len())
        .ok_or(SummaryReadError::OperationDoesNotFit)?;
    // A provider's item stands for the history it covered when the next
    // compaction is the provider's too, on a target that redeems it: that
    // history is neither read back nor summarized again. Grapt's own summary
    // needs text and rebuilds it from the durable rows.
    let provider_summaries = coverage == Coverage::Provider;
    let (context, until) = bounded_context(config, host, inbox, prompt, provider_summaries)?;
    let promoted_boundary = until
        .map(|until| structural::is_promoted_boundary(inbox, config.session, until))
        .transpose()
        .map_err(SummaryReadError::from)?
        .unwrap_or(false);
    let previous =
        grapt_store::compaction::latest_descriptor(inbox.store().connection(), config.session)
            .map_err(SummaryReadError::UnreadableDescriptor)?;
    let loaded =
        retained::RetainedContext::load(inbox, config.artifacts, config.session, config.input)
            .map_err(SummaryReadError::from)?;
    // A provider compaction retains from past the prior compaction's
    // cut, whichever kind that was.
    // Where the quoted history begins: the retained cut, or a later
    // summary floor when the history since the cut is past the read bounds.
    let window_from = structural::read_from(loaded.as_ref(), config.summary_floor);
    let prior_from = window_from.map(EventSeq::value);
    let assistant_opening_boundary = until
        .map(|until| {
            structural::is_complete_assistant_boundary(inbox, config.session, window_from, until)
        })
        .transpose()
        .map_err(SummaryReadError::from)?
        .unwrap_or(false);
    let messages = summary_messages(inbox, config.session, window_from, until)?;
    let (head, recent) = prepare_recent_units(config, host, inbox)?;
    let current = inbox
        .promoted_input(config.session, config.input)
        .map_err(SummaryReadError::UnreadableInput)?;
    if messages.len() > MAX_CONTEXT_ITEMS {
        return Err(SummaryReadError::TooManyCandidates.into());
    }
    let bounds = CutBounds {
        until,
        promoted_boundary,
        assistant_opening_boundary,
        current_seq: current.seq,
        head,
        prior_from,
        coverage,
        history_bytes,
    };
    let (cuts, exact_tail) =
        candidate_cuts(config, coverage_slot, inbox, &context, &messages, &bounds)?;
    let bound = coverage_bound(coverage_slot, inbox, config.session)?;
    let (from, text, base_removed_bytes, quote) = select_summary_cut(
        CutChoice {
            context: &context,
            session: config.session,
            prompt,
            budget,
            current_seq: current.seq,
            prior_from,
            coverage,
            cuts,
            exact_tail,
        },
        coverage_slot,
        bound,
    )?;
    let (previous_generation, source_epoch) = previous.map_or(
        (None, ContextEpoch::FIRST),
        |(generation, _, descriptor)| (Some(generation), descriptor.target_epoch()),
    );
    Ok(prefix_step::build_preparation(
        config,
        host,
        inbox,
        prefix_step::BuildPreparationArgs {
            context: &context,
            loaded: loaded.as_ref(),
            messages: &messages,
            compaction,
            from,
            head,
            current_seq: current.seq,
            base_removed_bytes,
            history_bytes,
            coverage,
            text,
            recent,
            quote,
            previous_generation,
            source_epoch,
        },
    )?)
}

/// The items `context` stands for as a request carries it.
pub(super) fn replaced(context: &RequestContext) -> Vec<CodexInputItem> {
    let summary = context.summary.as_deref().map(|summary| {
        CodexInputItem::Message(InputMessage {
            role: MessageRole::Assistant,
            content: retained_users::labelled_summary(summary, context.original_users),
        })
    });
    (context.preserved.rows.iter().map(|(_, item)| item.clone()))
        .chain(context.prefix.iter().cloned())
        .chain(summary)
        .chain(context.provider.iter().cloned())
        .chain(context.rows.iter().map(|(_, item)| item.clone()))
        .collect()
}

/// The request context up to the summary boundary, moved back one
/// preceding cut at a time while it is past capacity.
fn bounded_context<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
    inbox: &Inbox<S>,
    prompt: &str,
    provider_summaries: bool,
) -> Result<(RequestContext, Option<EventSeq>), PreparationError> {
    let unpreviewed = shell_preview::unpreviewed_builtin_tools(host.builtin_tools());
    let mut until = structural::summary_boundary(
        inbox,
        config.artifacts,
        config.session,
        config.input,
        config.summary_floor,
        Some(shell_preview::preview_budget(&unpreviewed)),
    )
    .map_err(SummaryReadError::from)?;
    let mut shrink_attempts = 0usize;
    loop {
        match request_context::assemble(
            config,
            host,
            inbox,
            prompt,
            false,
            until,
            provider_summaries,
        ) {
            Ok(context) => return Ok((context, until)),
            Err(error @ ContextError::Capacity(_)) if shrink_attempts < 16 => {
                let Some(previous) = structural::preceding_summary_cut(
                    inbox,
                    config.artifacts,
                    config.session,
                    config.input,
                    config.summary_floor,
                    until,
                )
                .map_err(SummaryReadError::from)?
                else {
                    return Err(error.into());
                };
                if Some(previous) == until {
                    return Err(SummaryReadError::StalledWindow.into());
                }
                until = Some(previous);
                shrink_attempts += 1;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// The assistant messages of the quoted window.
pub(super) fn summary_messages<S: ExposedStore>(
    inbox: &Inbox<S>,
    session: &SessionId,
    window_from: Option<EventSeq>,
    until: Option<EventSeq>,
) -> Result<Vec<grapt_session::AssistantMessage>, SummaryReadError> {
    let history = SessionHistoryStore::over(inbox.store());
    let history = match (window_from, until) {
        (Some(from), Some(until)) => history.fold_window_from(session, from, until),
        (Some(from), None) => history.fold_from(session, from),
        (None, Some(until)) => history.fold_window(session, until),
        (None, None) => history.fold(session),
    }
    .map_err(SummaryReadError::UnreadableAssistant)?;
    history
        .messages()
        .map_err(SummaryReadError::MalformedAssistant)
}

/// The safe cuts, ascending, and the opening of the exact tail Grapt's own
/// summary keeps verbatim.
fn candidate_cuts<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    coverage_slot: Option<&DiagnosisSlot>,
    inbox: &Inbox<S>,
    context: &RequestContext,
    messages: &[grapt_session::AssistantMessage],
    bounds: &CutBounds,
) -> Result<(Vec<u64>, Option<u64>), PreparationError> {
    let CutBounds {
        until,
        promoted_boundary,
        assistant_opening_boundary,
        current_seq,
        head,
        prior_from,
        coverage,
        history_bytes,
    } = *bounds;
    let mut cuts: Vec<_> = messages
        .iter()
        .map(|message| message.opened_at_seq)
        .collect();
    // Both an over-bound promoted input and an assistant opening whose
    // preceding exchanges are all complete are safe Step boundaries.
    if let Some(until) = until {
        if promoted_boundary
            || (assistant_opening_boundary
                && !messages.is_empty()
                && messages.iter().all(|message| message.terminal.is_some())
                && prior_from.is_none_or(|prior| until.value() > prior))
        {
            cuts.push(until.value());
        }
    }
    // Keep recent complete exchanges, newest first, under the same-target
    // calibrated 8K-token budget and a separate 32 KiB byte ceiling.
    // Original user messages have their own verbatim retention budget.
    // On tight windows (<24K, where retained_users caps below 2K units),
    // cap the verbatim working set to the same share so retained users,
    // summary and working set leave room inside the rebuilt request.
    let small_window_tail = config
        .retained_users
        .unit_cap()
        .filter(|units| *units < 2_048)
        .map_or(u64::MAX, |units| units as u64);
    let tail_units = coverage_slot
        .map_or(working_set::TOKEN_BUDGET, |slot| {
            slot.working_set_bytes(working_set::TOKEN_BUDGET)
        })
        .min(history_bytes / 4)
        .min(small_window_tail);
    let exact_tail = working_set::cut(
        (inbox, config.session),
        (&context.rows, context.summary.as_deref()),
        (current_seq, head),
        messages
            .iter()
            // Leave at least one assistant exchange for the summary.
            // An older user input alone is not a useful compacted prefix.
            .skip(1)
            .rev()
            .filter(|message| message.terminal.is_some())
            .map(|message| message.opened_at_seq)
            .filter(|cut| prior_from.is_none_or(|prior| *cut > prior)),
        usize::try_from(tail_units).map_err(SummaryReadError::WorkingSetBudgetOutOfRange)?,
    )
    .map_err(SummaryReadError::from)?;
    // Before the next attempt opens, a fully settled history has a safe
    // final cut too. Otherwise the newest oversized tool result would
    // remain in the suffix until another provider call had already opened.
    // Grapt's own summary keeps a small exact tail verbatim instead; a
    // provider's item already covers that tail.
    // The exchange the prior compaction kept verbatim at its cut is
    // summarized again only once what it kept is itself past the budget:
    // then no later cut exists and nothing else can make progress.
    let kept_past_budget = match prior_from {
        Some(prior) => {
            let kept = retained_bytes(context, prior, current_seq)?;
            u64::try_from(kept).map_or(true, |kept| kept > history_bytes)
        }
        None => false,
    };
    if !messages.is_empty()
        && messages.iter().all(|message| message.terminal.is_some())
        && (coverage == Coverage::Provider
            || prior_from.is_none_or(|prior| {
                messages.iter().any(|message| {
                    message.opened_at_seq > prior
                        || (kept_past_budget && message.opened_at_seq == prior)
                })
            }))
        && until.is_none_or(|until| head < until.value())
        && (exact_tail.is_none() || coverage == Coverage::Provider)
    {
        cuts.push(head);
    }
    cuts.sort_unstable();
    cuts.dedup();
    Ok((cuts, exact_tail))
}

/// A summary that stands for the coding request (a provider's item, or
/// the cache-warm summary extending it) covers no row the request could
/// not carry: its cut stops at the first content after the head the
/// request was planned at, or at the next input its own context stopped
/// before, and later rows stay exact.
fn coverage_bound<S: ExposedStore>(
    coverage_slot: Option<&DiagnosisSlot>,
    inbox: &Inbox<S>,
    session: &SessionId,
) -> Result<Option<u64>, SummaryReadError> {
    Ok(
        match coverage_slot.and_then(admission::DiagnosisSlot::covered) {
            Some(covered) => {
                let after = first_content_after(inbox, session, covered.head)?;
                after.into_iter().chain(covered.ceiling).min()
            }
            None => None,
        },
    )
}

/// The original users and recovery reference the rebuilt request carries
/// for `[preserved_prefix_until..from]` before the summary, together with how
/// many leading items are durable retained user inputs.
pub(super) fn summary_prefix<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
    inbox: &Inbox<S>,
    compaction: &CompactionId,
    preserved_prefix_until: Option<EventSeq>,
    from: u64,
    head: u64,
) -> Result<(Vec<CodexInputItem>, usize, Option<usize>), SummaryReadError> {
    let (mut prefix, _, users, tool_ledger) = retained_users::prefix_marked(
        inbox,
        config.artifacts,
        host,
        (config.session, config.input),
        (preserved_prefix_until, EventSeq::new(from)),
        retained_users::PrefixPolicy {
            original_users: true,
            omit_tool_ledger: false,
        },
        config.retained_users,
    )?;
    let anchor = recovery_reference::anchor(inbox, config.session, EventSeq::new(from))?;
    prefix.push(recovery_reference::item(
        config.session,
        compaction,
        (EventSeq::new(from), EventSeq::new(head)),
        &anchor,
        config.retained_users.history_tool(),
    ));
    Ok((prefix, users, tool_ledger))
}

/// Capture the invariant governing-objective and live-tail seed so
/// [`rebuild_protected_minimum`] can recompute [`SummaryPreparation::protected_minimum`]
/// after any preserved-prefix step-down without re-reading durable history.
pub(super) fn protected_minimum_seed(
    context: &RequestContext,
    from: u64,
    current_seq: u64,
) -> ProtectedMinimumSeed {
    let first_user = context
        .first_user
        .filter(|seq| *seq < current_seq)
        .and_then(|first_seq| {
            context
                .preserved
                .rows
                .iter()
                .chain(context.rows.iter())
                .find(|(seq, _)| *seq == first_seq)
                .map(|(seq, item)| (*seq, item.clone()))
        });
    let live_from = current_seq.max(from);
    let mut live_tail = Vec::new();
    if current_seq < live_from && first_user.as_ref().map(|(seq, _)| *seq) != Some(current_seq) {
        if let Some((_, item)) = context
            .preserved
            .rows
            .iter()
            .chain(context.rows.iter())
            .find(|(seq, _)| *seq == current_seq)
        {
            live_tail.push(item.clone());
        }
    }
    live_tail.extend(
        context
            .rows
            .iter()
            .filter(|(seq, _)| *seq >= live_from)
            .map(|(_, item)| item.clone()),
    );
    ProtectedMinimumSeed {
        first_user,
        live_tail,
    }
}

/// Strictly mandatory protected minimum history items for a given
/// `preserved_until` choice: governing objective (distinct from current input)
/// plus the surviving active current turn.
pub(super) fn rebuild_protected_minimum(
    seed: &ProtectedMinimumSeed,
    prefix: &[CodexInputItem],
    retained_users_count: usize,
    preserved_until: Option<u64>,
) -> Vec<CodexInputItem> {
    let mut minimum = Vec::with_capacity(1 + seed.live_tail.len());
    let objective_in_preserved = seed
        .first_user
        .as_ref()
        .is_some_and(|(seq, _)| preserved_until.is_some_and(|until| *seq < until));
    if retained_users_count > 0 && !objective_in_preserved {
        if let Some(objective) = prefix.first() {
            minimum.push(objective.clone());
        }
    } else if let Some((_, item)) = &seed.first_user {
        minimum.push(item.clone());
    }
    minimum.extend(seed.live_tail.iter().cloned());
    minimum
}

/// The positions and policy a summary's candidate cuts are drawn under.
#[derive(Clone, Copy)]
struct CutBounds {
    until: Option<EventSeq>,
    promoted_boundary: bool,
    assistant_opening_boundary: bool,
    current_seq: u64,
    head: u64,
    prior_from: Option<u64>,
    coverage: Coverage,
    history_bytes: u64,
}

impl SummaryPreparation {
    /// Quote less of the oldest history: the same rows, a smaller budget. Whether
    /// anything fits.
    pub fn requote(&mut self, budget: usize) -> Result<bool, SummaryReadError> {
        let Some(quote) = &self.quote else {
            return Ok(false);
        };
        // A budget that cannot hold the instruction holds no quote at all.
        if budget <= SUMMARY_INSTRUCTION.len() {
            return Ok(false);
        }
        match quote.text(budget)? {
            Some(text) => {
                self.text = text;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Remove the generated settled-tool ledger from `prefix` when committing
    /// a deterministic fallback checkpoint that already carries decayed
    /// receipts, matching `RetainedContext::load` restart replay byte-for-byte.
    pub fn drop_tool_ledger(&mut self) {
        if let Some(index) = self.tool_ledger_index.take() {
            if index < self.prefix.len() {
                self.prefix.remove(index);
            }
        }
    }

    pub fn rebuilt_input(&self, summary: &str) -> Vec<CodexInputItem> {
        self.rebuilt_input_with_evidence(summary, None)
    }

    pub fn rebuilt_input_with_evidence(
        &self,
        summary: &str,
        evidence: Option<&super::evidence_rehydration::VerifiedEvidenceSnapshot>,
    ) -> Vec<CodexInputItem> {
        let mut input = self.preserved_prefix.clone();
        if super::prefix_preservation::boundary_needs_response_start(
            !self.preserved_prefix.is_empty(),
            &self.prefix,
            true,
        ) {
            input.push(CodexInputItem::AssistantResponseStart);
        }
        input.extend_from_slice(&self.prefix);
        if let Some(snapshot) = evidence {
            input.push(snapshot.as_input_item());
        }
        input.push(CodexInputItem::Message(InputMessage {
            role: MessageRole::Assistant,
            content: retained_users::labelled_summary(summary, true),
        }));
        input.extend_from_slice(&self.retained);
        input
    }

    /// The rebuilt input a provider compaction of this cut leaves: its
    /// opaque items stand where Grapt's summary would.
    pub fn rebuilt_provider_input(
        &self,
        items: &[grapt_provider::ProviderReplay],
    ) -> Vec<CodexInputItem> {
        self.rebuilt_provider_input_with_evidence(items, None)
    }

    pub fn rebuilt_provider_input_with_evidence(
        &self,
        items: &[grapt_provider::ProviderReplay],
        evidence: Option<&super::evidence_rehydration::VerifiedEvidenceSnapshot>,
    ) -> Vec<CodexInputItem> {
        let mut input = self.preserved_prefix.clone();
        input.extend_from_slice(&self.prefix);
        if let Some(snapshot) = evidence {
            input.push(snapshot.as_input_item());
        }
        input.extend(items.iter().cloned().map(CodexInputItem::ProviderReplay));
        input.extend_from_slice(&self.retained);
        input
    }
}

/// The first row after `head` a request planned at `head` could not carry.
fn first_content_after<S: ExposedStore>(
    inbox: &Inbox<S>,
    session: &SessionId,
    head: u64,
) -> Result<Option<u64>, SummaryReadError> {
    grapt_store::session_event_queries::bounds::first_content_after(
        inbox.store(),
        session,
        EventSeq::new(head),
    )
    .map(|seq| seq.map(EventSeq::value))
    .map_err(SummaryReadError::QueryFailed)
}

#[derive(Debug, thiserror::Error)]
pub enum CoverageReadError {
    #[error("{0}")]
    UnreadableHistory(#[from] grapt_store::session_event_queries::SessionQueryError),
    #[error("{0}")]
    UnreadableInput(#[from] grapt_session::inbox::InboxError),
}

impl From<CoverageReadError> for grapt_runtime::PlanRefusal {
    fn from(error: CoverageReadError) -> Self {
        Self::from(error.to_string())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SummaryReadError {
    #[error("{0}")]
    UnreadableAssistant(#[source] grapt_session::HistoryReadError),
    #[error("{0}")]
    MalformedAssistant(#[source] grapt_session::HistoryError),
    #[error("{0}")]
    EncodeHistory(#[source] serde_json::Error),
    #[error("{0}")]
    QueryFailed(#[from] grapt_store::session_event_queries::SessionQueryError),
    #[error("{0}")]
    UnreadableInput(#[from] grapt_session::inbox::InboxError),
    #[error("{0}")]
    UnreadableDescriptor(#[from] grapt_store::compaction::CompactionError),
    #[error("{0}")]
    BoundaryUnreadable(#[from] StructuralReadError),
    #[error("{0}")]
    RetainedUnreadable(#[from] RetainedError),
    #[error("{0}")]
    UserPrefixUnreadable(#[from] RetainedUsersError),
    #[error("{0}")]
    RecoveryReferenceUnreadable(#[from] RecoveryReferenceError),
    #[error("{0}")]
    WindowUnreadable(#[from] ContextError),
    #[error("{0}")]
    GatewayFailed(#[from] grapt_store::gateway::GatewayError),
    #[error("compaction recent projection failed: {0}")]
    UnreadableRecent(#[source] RecentPreparationError),
    #[error("model context cannot fit the bounded summary operation")]
    OperationDoesNotFit,
    #[error("summary source head is invalid")]
    MissingSourceHead,
    #[error("summary candidate count exceeds context bound")]
    TooManyCandidates,
    #[error("summary window did not advance to a preceding cut")]
    StalledWindow,
    #[error("no history past the prior compaction's cut to compact")]
    NoHistoryAfterCut,
    #[error("retained byte count overflowed")]
    RetainedByteOverflow,
    #[error("summary instruction exceeds its operation budget")]
    InstructionTooLarge,
    #[error("summary byte count overflowed")]
    SummaryByteOverflow,
    #[error("projection boundary underflow")]
    ProjectionBoundaryUnderflow,
    #[error("working-set budget exceeds usize")]
    WorkingSetBudgetOutOfRange(#[source] std::num::TryFromIntError),
    #[error("{0}")]
    WorkingSetUnreadable(#[from] working_set::WorkingSetError),
    #[error("{0}")]
    PreservedPrefixUnreadable(#[from] PrefixPlanError),
    #[error("{0}")]
    UnknownEffectsUnreadable(#[from] super::unknown_effects::UnknownEffectsError),
}

#[cfg(any(test, feature = "testkit"))]
impl From<SummaryReadError> for String {
    fn from(error: SummaryReadError) -> Self {
        error.to_string()
    }
}

fn select_summary_cut(
    choice: CutChoice<'_>,
    coverage_slot: Option<&DiagnosisSlot>,
    bound: Option<u64>,
) -> Result<quote::Selected, PreparationError> {
    // The quoted history itself stops at the next input's ceiling, so no
    // cut ever passes it, whatever request the summary extends.
    let scope = (choice.context.ceiling != u64::MAX).then_some(choice.context.ceiling);
    let mut selected = choice.select(bound.into_iter().chain(scope).min())?;
    if selected.is_none() && bound.is_some() && choice.coverage == Coverage::Text {
        // Nothing the request carried can be summarized on its own: Grapt's
        // summary quotes durable history instead and extends no request.
        if let Some(slot) = coverage_slot {
            slot.discard_request();
        }
        selected = choice.select(scope)?;
    }
    selected.ok_or_else(|| match choice.coverage {
        Coverage::Text => PreparationError::no_prefix(),
        Coverage::Provider => SummaryReadError::NoHistoryAfterCut.into(),
    })
}

fn prepare_recent_units<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
    inbox: &Inbox<S>,
) -> Result<(u64, Vec<u16>), SummaryReadError> {
    let source_head =
        grapt_store::session_event_queries::bounds::head(inbox.store(), config.session)
            .map_err(SummaryReadError::QueryFailed)?
            .ok_or(SummaryReadError::MissingSourceHead)?;
    let head = source_head.value();
    let recent = recent::prepare_recent(inbox, config.artifacts, host, config.session, head)
        .map_err(SummaryReadError::UnreadableRecent)?;
    if !grapt_types::protocol::utf16_fits_dto_string(&recent) {
        return Err(SummaryReadError::UnreadableRecent(
            RecentPreparationError::Projection(
                recent::RecentProjectionError::InvalidPublishedText(
                    "utf16 text exceeds its dto string bound",
                ),
            ),
        ));
    }
    Ok((head, recent))
}
