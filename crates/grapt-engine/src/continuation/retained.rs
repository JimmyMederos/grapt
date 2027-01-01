//! Rebuild a request only from a committed descriptor and verified artifacts.

use super::artifact_reads::{read_text as read_artifact_text, ArtifactReadError};
use super::evidence_rehydration::{self, VerifiedEvidenceSnapshot, MAX_EVIDENCE_SNAPSHOT_BYTES};
use grapt_session::inbox::Inbox;
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_types::{
    CaptureDisposition, CompactionSummary, EventId, EventSeq, MessageId, RetainedHistory, SessionId,
};

pub const LEGACY_ORIGINAL_USERS_POLICY: &str = "scc-original-users-v4";
pub const RETENTION_POLICY: &str = "scc-warm-prefix-v5";
pub use grapt_types::DETERMINISTIC_FALLBACK_RETENTION_POLICY;
pub const MAX_SELECTION_BYTES: u64 = 16 * 1024;
pub const MAX_SUMMARY_BYTES: u64 = 64 * 1024;
/// The most a provider compaction artifact may hold: its items' retained
/// states, as received. The items alone may fill
/// [`grapt_provider::MAX_COMPACTION_ITEM_BYTES`]; the rest is for their
/// framing, escaping and any fields the replay ignores.
pub const MAX_PROVIDER_SUMMARY_BYTES: u64 = 320 * 1024;
/// The most compaction items one provider compaction may commit.
pub const MAX_COMPACTION_ITEMS: usize = 4;

/// What a committed compaction left in place of the history it covered.
#[derive(Debug)]
pub enum RetainedSummary {
    /// a Grapt summary text.
    Text(String),
    /// The provider's opaque compaction items. Only the target that produced
    /// them may be sent them (`ProviderReplay::redeemable_for`).
    Provider(Vec<grapt_provider::ProviderReplay>),
}

#[derive(Debug)]
pub struct Selection {
    pub session: SessionId,
    pub input: MessageId,
    pub compaction: grapt_types::CompactionId,
    pub from: u64,
    pub source_head: u64,
    /// Exclusive upper sequence bound of the contiguous leading prefix
    /// `[0..preserved_prefix_until)` kept verbatim ahead of this compaction's
    /// boundary delta and summary (`scc-warm-prefix-v5`).
    pub preserved_prefix_until: Option<u64>,
    pub admission: Option<AdmissionDiagnosis>,
    /// What provider compaction did for this descriptor, when it was asked to.
    pub server: Option<ServerOutcome>,
    /// The request planned for Grapt's own first summary call, so a benchmark can
    /// count cold summaries by cause. The one retry after
    /// an unusable summary is always cold; the call
    /// count shows whether it ran.
    pub summary_plan: Option<SummaryPlan>,
}

/// The request planned for a committed Grapt summary's first call: the cache-warm
/// extension of the coding request, or the cold request (history quoted as
/// data) and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryPlan {
    Warm,
    ColdNoCodingRequest,
    /// The coding request offered hosted search and the summary attempt could
    /// not grant it (SC-CACHE-07).
    ColdHostedToolOffered,
    ColdIssuedModelChanged,
    /// The warm request did not fit, or its summary was unusable (cut at its
    /// output bound, or no progress), so the quote was summarized cold. One
    /// name for every warm refusal keeps descriptors readable by releases
    /// that know no other.
    ColdWarmOverBudget,
    /// The provider compaction, offered hosted search, answered with anything
    /// but exactly one compaction item.
    ColdCompactionResponseNotSingleItem,
    /// Text summarization failed and the turn was rescued in-turn with a
    /// bounded deterministic compaction checkpoint from durable history.
    DeterministicFallback,
}

impl SummaryPlan {
    const ALL: [Self; 7] = [
        Self::Warm,
        Self::ColdNoCodingRequest,
        Self::ColdHostedToolOffered,
        Self::ColdIssuedModelChanged,
        Self::ColdWarmOverBudget,
        Self::ColdCompactionResponseNotSingleItem,
        Self::DeterministicFallback,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Warm => "warm",
            Self::ColdNoCodingRequest => "cold:no-coding-request",
            Self::ColdHostedToolOffered => "cold:hosted-tool-offered",
            Self::ColdIssuedModelChanged => "cold:issued-model-changed",
            Self::ColdWarmOverBudget => "cold:warm-over-budget",
            Self::ColdCompactionResponseNotSingleItem => "cold:compaction-response-not-single-item",
            Self::DeterministicFallback => "deterministic-fallback",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|plan| plan.name() == name)
    }
}

/// The outcome of a provider compaction attempt, recorded with the
/// descriptor it led to so a benchmark can count fallbacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerOutcome {
    /// The provider's items were committed, from a call reporting these
    /// input and output tokens.
    Committed {
        items: usize,
        bytes: usize,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        /// Text the provider sent beside its items, which the commit ignored,
        /// so row A can count it. Encoded only when
        /// nonzero.
        ignored_text_bytes: usize,
    },
    /// a Grapt summary was committed instead, for this reason.
    Fallback { reason: String },
}

#[derive(Debug)]
pub struct AdmissionDiagnosis {
    pub trigger: grapt_types::CompactionTrigger,
    pub estimate_basis: &'static str,
    pub estimate: u64,
    pub rebuilt_estimate: Option<u64>,
    pub budget: u64,
    pub removed_bytes: usize,
    /// Retained history rows plus the labelled summary. The deterministic facts
    /// block is not included; admission and the rebuilt check count it.
    pub retained_bytes: usize,
}

impl Selection {
    pub fn encode(&self) -> serde_json::Value {
        let mut value = serde_json::json!({"session":self.session.as_str(), "input":self.input.as_str(),
            "compaction":self.compaction.as_str(), "from":self.from, "source_head":self.source_head});
        if let (Some(root), Some(diagnosis)) = (value.as_object_mut(), &self.admission) {
            let mut admission = serde_json::json!({
                "trigger": trigger_name(diagnosis.trigger),
                "estimateBasis": diagnosis.estimate_basis,
                "estimate": diagnosis.estimate,
                "budget": diagnosis.budget,
                "removedBytes": diagnosis.removed_bytes,
                "retainedBytes": diagnosis.retained_bytes,
            });
            if let (Some(object), Some(estimate)) =
                (admission.as_object_mut(), diagnosis.rebuilt_estimate)
            {
                object.insert("rebuiltEstimate".to_owned(), estimate.into());
            }
            root.insert("admission".to_owned(), admission);
        }
        if let (Some(root), Some(server)) = (value.as_object_mut(), &self.server) {
            root.insert(
                "serverSide".to_owned(),
                match server {
                    ServerOutcome::Committed {
                        items,
                        bytes,
                        input_tokens,
                        output_tokens,
                        ignored_text_bytes,
                    } => {
                        let mut outcome = serde_json::json!({"outcome":"committed","items":items,
                            "bytes":bytes,"inputTokens":input_tokens,"outputTokens":output_tokens});
                        if let (Some(object), true) =
                            (outcome.as_object_mut(), *ignored_text_bytes > 0)
                        {
                            object.insert(
                                "ignoredTextBytes".to_owned(),
                                (*ignored_text_bytes).into(),
                            );
                        }
                        outcome
                    }
                    ServerOutcome::Fallback { reason } => {
                        serde_json::json!({"outcome":"fallback","reason":reason})
                    }
                },
            );
        }
        if let (Some(root), Some(plan)) = (value.as_object_mut(), self.summary_plan) {
            root.insert("summaryPlan".to_owned(), plan.name().into());
        }
        if let (Some(root), Some(until)) = (value.as_object_mut(), self.preserved_prefix_until) {
            root.insert("preservedPrefixUntil".to_owned(), until.into());
        }
        value
    }

    pub fn decode(text: &str) -> Result<Self, SelectionDecodeError> {
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(SelectionDecodeError::InvalidJson)?;
        let object = value.as_object().ok_or(SelectionDecodeError::NotAnObject)?;
        let optional = usize::from(object.contains_key("admission"))
            + usize::from(object.contains_key("serverSide"))
            + usize::from(object.contains_key("summaryPlan"))
            + usize::from(object.contains_key("preservedPrefixUntil"));
        if object.len() != 5 + optional {
            return Err(SelectionDecodeError::InvalidCoordinates);
        }
        let string = |key| {
            object
                .get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|value| value.len() <= 256)
                .ok_or(SelectionDecodeError::MissingOrOversizedId)
        };
        let admission = object.get("admission").map(decode_admission).transpose()?;
        let server = object.get("serverSide").map(decode_server).transpose()?;
        let summary_plan = object
            .get("summaryPlan")
            .map(|plan| {
                plan.as_str()
                    .and_then(SummaryPlan::parse)
                    .ok_or(SelectionDecodeError::InvalidPlan)
            })
            .transpose()?;
        let preserved_prefix_until = object
            .get("preservedPrefixUntil")
            .map(|until| {
                until
                    .as_u64()
                    .ok_or(SelectionDecodeError::InvalidPreservedPrefixUntil)
            })
            .transpose()?;
        Ok(Self {
            session: string("session")?
                .parse::<SessionId>()
                .map_err(SelectionDecodeError::InvalidIdentity)?,
            input: string("input")?
                .parse::<MessageId>()
                .map_err(SelectionDecodeError::InvalidIdentity)?,
            compaction: grapt_types::CompactionId::new(string("compaction")?)
                .ok_or(SelectionDecodeError::InvalidCompactionId)?,
            from: object
                .get("from")
                .and_then(serde_json::Value::as_u64)
                .ok_or(SelectionDecodeError::InvalidStart)?,
            source_head: object
                .get("source_head")
                .and_then(serde_json::Value::as_u64)
                .ok_or(SelectionDecodeError::InvalidHead)?,
            preserved_prefix_until,
            admission,
            server,
            summary_plan,
        })
    }
}

fn decode_server(value: &serde_json::Value) -> Result<ServerOutcome, SelectionDecodeError> {
    let object = value
        .as_object()
        .ok_or(SelectionDecodeError::ServerOutcomeNotAnObject)?;
    let count = |key: &str| {
        object
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
            .ok_or(SelectionDecodeError::InvalidServerCount)
    };
    match object.get("outcome").and_then(serde_json::Value::as_str) {
        Some("committed")
            if object.len() == 5 + usize::from(object.contains_key("ignoredTextBytes")) =>
        {
            let tokens = |key: &str| match object.get(key) {
                Some(serde_json::Value::Null) => Ok(None),
                Some(value) => value
                    .as_u64()
                    .map(Some)
                    .ok_or(SelectionDecodeError::InvalidTokenCount),
                None => Err(SelectionDecodeError::MissingTokenCount),
            };
            Ok(ServerOutcome::Committed {
                items: count("items")?,
                bytes: count("bytes")?,
                input_tokens: tokens("inputTokens")?,
                output_tokens: tokens("outputTokens")?,
                ignored_text_bytes: match object.get("ignoredTextBytes") {
                    None => 0,
                    Some(_) => match count("ignoredTextBytes")? {
                        0 => return Err(SelectionDecodeError::InvalidIgnoredText),
                        bytes => bytes,
                    },
                },
            })
        }
        Some("fallback") if object.len() == 2 => Ok(ServerOutcome::Fallback {
            reason: object
                .get("reason")
                .and_then(serde_json::Value::as_str)
                .filter(|reason| !reason.is_empty() && reason.len() <= 64)
                .ok_or(SelectionDecodeError::InvalidFallbackReason)?
                .to_owned(),
        }),
        _ => Err(SelectionDecodeError::MalformedServerOutcome),
    }
}

#[derive(Debug)]
pub struct RetainedContext {
    pub compaction: grapt_types::CompactionId,
    pub identity: grapt_types::RequestContextIdentity,
    pub original_users: bool,
    pub omit_tool_ledger: bool,
    pub generation: EventId,
    /// The input kept verbatim when this descriptor was committed, including
    /// when the cut lies after its promotion. It stays in the exact tail.
    pub input: MessageId,
    pub from: EventSeq,
    /// Exclusive upper sequence bound of the verbatim preserved leading prefix,
    /// strictly below `from`, when `scc-warm-prefix-v5` preserved one.
    pub preserved_prefix_until: Option<EventSeq>,
    /// The newest durable event the committed compaction had seen.
    pub source_head: EventSeq,
    /// The durable event that replaced the conversation prefix.
    pub rewritten_at: EventSeq,
    pub summary: RetainedSummary,
    /// Frozen verified evidence snapshot captured at compaction commit time.
    pub verified_evidence: Option<VerifiedEvidenceSnapshot>,
}

impl RetainedContext {
    pub fn load<S: grapt_session::inbox::ExposedStore>(
        inbox: &Inbox<S>,
        artifacts: &FilesystemArtifactStore,
        session: &SessionId,
        input: &MessageId,
    ) -> Result<Option<Self>, RetainedError> {
        // Ordinary replay can rebuild from durable history when an opaque
        // item is lost. Replacing that history requires a stricter read.
        match Self::load_for_checkpoint(inbox, artifacts, session, input) {
            Err(RetainedError::UnreadableProviderSummary) => Ok(None),
            result => result,
        }
    }

    pub(super) fn load_for_checkpoint<S: grapt_session::inbox::ExposedStore>(
        inbox: &Inbox<S>,
        artifacts: &FilesystemArtifactStore,
        session: &SessionId,
        input: &MessageId,
    ) -> Result<Option<Self>, RetainedError> {
        let Some((generation, committed, descriptor)) =
            grapt_store::compaction::latest_visible_descriptor(inbox.store().connection(), session)
                .map_err(RetainedError::UnreadableContext)?
        else {
            return Ok(None);
        };
        let policy = descriptor.retention_policy().as_str();
        if !matches!(
            policy,
            RETENTION_POLICY
                | DETERMINISTIC_FALLBACK_RETENTION_POLICY
                | LEGACY_ORIGINAL_USERS_POLICY
                | "scc-working-tail-v3"
                | "scc-completed-prefix-v2"
                | "scc-recent-step-v1"
        ) {
            return Err(RetainedError::UnsupportedPolicy);
        }
        let selection = read_validated_selection(artifacts, session, committed, &descriptor)?;
        let selected = inbox
            .promoted_input(session, &selection.input)
            .map_err(RetainedError::UnreadableInput)?;
        let current = inbox
            .promoted_input(session, input)
            .map_err(RetainedError::UnreadableInput)?;
        if selected.seq > selection.source_head || current.seq < selected.seq {
            return Err(RetainedError::EarlierInput);
        }
        let summary = load_retained_summary(artifacts, descriptor.summary())?
            .ok_or(RetainedError::UnreadableProviderSummary)?;
        let verified_evidence = descriptor
            .verified_evidence()
            .and_then(|artifact| load_verified_evidence(artifacts, artifact));
        Ok(Some(Self {
            compaction: descriptor.id().clone(),
            identity: grapt_types::RequestContextIdentity {
                window: descriptor.target_window().clone(),
                epoch: descriptor.target_epoch(),
                descriptor: generation.clone(),
            },
            generation,
            original_users: matches!(
                policy,
                RETENTION_POLICY
                    | LEGACY_ORIGINAL_USERS_POLICY
                    | DETERMINISTIC_FALLBACK_RETENTION_POLICY
            ),
            omit_tool_ledger: policy == DETERMINISTIC_FALLBACK_RETENTION_POLICY
                || selection.summary_plan == Some(SummaryPlan::DeterministicFallback),
            input: selection.input,
            from: EventSeq::new(selection.from),
            preserved_prefix_until: selection.preserved_prefix_until.map(EventSeq::new),
            source_head: EventSeq::new(selection.source_head),
            rewritten_at: committed,
            summary,
            verified_evidence,
        }))
    }
}

/// What a Session's newest visible compaction covers, without restoring it.
#[derive(Debug)]
pub struct VisibleCut {
    /// History from here on is still sent as it was.
    pub from: EventSeq,
    /// History before here is, too, when the compaction kept a prefix.
    pub preserved_prefix_until: Option<EventSeq>,
    pub summary: CompactionSummary,
}

/// The cut a request over `session` is planned from, read only.
pub fn visible_cut(
    store: &grapt_store::EventStore,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
) -> Result<Option<VisibleCut>, RetainedError> {
    let Some((_, committed, descriptor)) =
        grapt_store::compaction::latest_visible_descriptor(store.connection(), session)
            .map_err(RetainedError::UnreadableContext)?
    else {
        return Ok(None);
    };
    let selection = read_validated_selection(artifacts, session, committed, &descriptor)?;
    Ok(Some(VisibleCut {
        from: EventSeq::new(selection.from),
        preserved_prefix_until: selection.preserved_prefix_until.map(EventSeq::new),
        summary: descriptor.summary().clone(),
    }))
}

fn load_retained_summary(
    artifacts: &FilesystemArtifactStore,
    summary: &CompactionSummary,
) -> Result<Option<RetainedSummary>, RetainedError> {
    match summary {
        CompactionSummary::ClientReadable { artifact } => {
            if artifact.length() > MAX_SUMMARY_BYTES {
                return Err(RetainedError::SummaryTooLarge);
            }
            let text = read_artifact_text(
                artifacts,
                artifact,
                CaptureDisposition::Complete,
                "compaction summary",
            )?;
            if text.as_str().trim().is_empty() {
                return Err(RetainedError::EmptySummary);
            }
            Ok(Some(RetainedSummary::Text(text.as_str().to_owned())))
        }
        // An unreadable or corrupt provider compaction is not a failure: the
        // history it covered is still durable, so the request is rebuilt from
        // that history as if the compaction were absent.
        CompactionSummary::ProviderBound {
            artifact,
            compatibility,
        } => Ok(provider_items(artifacts, artifact, compatibility).map(RetainedSummary::Provider)),
    }
}

/// Optional verified evidence degrades gracefully to `None` when missing,
/// oversize, or corrupt so a damaged optional artifact never bricks replay.
fn load_verified_evidence(
    artifacts: &FilesystemArtifactStore,
    artifact: &grapt_types::ArtifactRef,
) -> Option<VerifiedEvidenceSnapshot> {
    if artifact.length() > MAX_EVIDENCE_SNAPSHOT_BYTES {
        return None;
    }
    let raw = read_artifact_text(
        artifacts,
        artifact,
        CaptureDisposition::Complete,
        "verified evidence",
    )
    .ok()?;
    evidence_rehydration::decode_snapshot(raw.as_str()).ok()
}

fn read_validated_selection(
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    committed: EventSeq,
    descriptor: &grapt_types::CompactionDescriptor,
) -> Result<Selection, RetainedError> {
    let RetainedHistory::DeterministicSelection {
        descriptor: selection,
    } = descriptor.retained()
    else {
        return Err(RetainedError::MissingSelection);
    };
    if descriptor.baseline() != selection || descriptor.next_request().context() != selection {
        return Err(RetainedError::SelectionMismatch);
    }
    if selection.length() > MAX_SELECTION_BYTES {
        return Err(RetainedError::SelectionTooLarge);
    }
    let raw = read_artifact_text(
        artifacts,
        selection,
        CaptureDisposition::Complete,
        "retained selection",
    )?;
    let selection = Selection::decode(raw.as_str()).map_err(RetainedError::MalformedSelection)?;
    if &selection.session != session
        || &selection.compaction != descriptor.id()
        || selection.from > selection.source_head
        || selection.source_head >= committed.value()
    {
        return Err(RetainedError::ForeignLineage);
    }
    if let Some(until) = selection.preserved_prefix_until {
        if descriptor.retention_policy().as_str() != RETENTION_POLICY
            || until == 0
            || until >= selection.from
        {
            return Err(RetainedError::ForeignLineage);
        }
    }
    Ok(selection)
}

/// The compaction items a provider-bound descriptor committed, restored for
/// the generating target, or `None` when the artifact cannot be read or any
/// item does not restore.
fn provider_items(
    artifacts: &FilesystemArtifactStore,
    artifact: &grapt_types::ArtifactRef,
    compatibility: &grapt_types::SummaryCompatibility,
) -> Option<Vec<grapt_provider::ProviderReplay>> {
    if artifact.length() > MAX_PROVIDER_SUMMARY_BYTES {
        return None;
    }
    let text = read_artifact_text(
        artifacts,
        artifact,
        CaptureDisposition::Complete,
        "provider compaction",
    )
    .ok()?;
    let value: serde_json::Value = serde_json::from_str(text.as_str()).ok()?;
    let states = value.get("items")?.as_array()?;
    if states.is_empty() || states.len() > MAX_COMPACTION_ITEMS {
        return None;
    }
    states
        .iter()
        .map(|state| {
            grapt_provider::ProviderReplay::restore(
                compatibility.provider().clone(),
                compatibility.model().clone(),
                compatibility.variant().cloned(),
                state.as_str()?,
            )
            .ok()
            .filter(grapt_provider::ProviderReplay::is_responses_compaction)
        })
        .collect()
}

fn decode_admission(value: &serde_json::Value) -> Result<AdmissionDiagnosis, SelectionDecodeError> {
    let object = value
        .as_object()
        .ok_or(SelectionDecodeError::AdmissionNotAnObject)?;
    if !matches!(object.len(), 6 | 7)
        || (object.len() == 7 && !object.contains_key("rebuiltEstimate"))
    {
        return Err(SelectionDecodeError::InvalidAdmissionFields);
    }
    let string = |key| {
        object
            .get(key)
            .and_then(serde_json::Value::as_str)
            .ok_or(SelectionDecodeError::MissingAdmissionString)
    };
    let number = |key| {
        object
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .ok_or(SelectionDecodeError::MissingAdmissionNumber)
    };
    let trigger = match string("trigger")? {
        "contextOverflow" => grapt_types::CompactionTrigger::ContextOverflow,
        "policyThreshold" => grapt_types::CompactionTrigger::PolicyThreshold,
        "userRequested" => grapt_types::CompactionTrigger::UserRequested,
        "emergencyHeadroom" => grapt_types::CompactionTrigger::EmergencyHeadroom,
        "structuralBound" => grapt_types::CompactionTrigger::StructuralBound,
        _ => return Err(SelectionDecodeError::UnknownTrigger),
    };
    let estimate_basis = match string("estimateBasis")? {
        "confirmed-prefix" => "confirmed-prefix",
        "estimated" => "estimated",
        "structural-window" => "structural-window",
        _ => return Err(SelectionDecodeError::UnknownEstimateBasis),
    };
    Ok(AdmissionDiagnosis {
        trigger,
        estimate_basis,
        estimate: number("estimate")?,
        rebuilt_estimate: object
            .get("rebuiltEstimate")
            .map(|_| number("rebuiltEstimate"))
            .transpose()?,
        budget: number("budget")?,
        removed_bytes: usize::try_from(number("removedBytes")?)
            .map_err(SelectionDecodeError::RemovedBytesOutOfRange)?,
        retained_bytes: usize::try_from(number("retainedBytes")?)
            .map_err(SelectionDecodeError::RetainedBytesOutOfRange)?,
    })
}

fn trigger_name(trigger: grapt_types::CompactionTrigger) -> &'static str {
    match trigger {
        grapt_types::CompactionTrigger::ContextOverflow => "contextOverflow",
        grapt_types::CompactionTrigger::PolicyThreshold => "policyThreshold",
        grapt_types::CompactionTrigger::UserRequested => "userRequested",
        grapt_types::CompactionTrigger::EmergencyHeadroom => "emergencyHeadroom",
        grapt_types::CompactionTrigger::StructuralBound => "structuralBound",
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SelectionDecodeError {
    #[error("{0}")]
    InvalidJson(#[source] serde_json::Error),
    #[error("{0}")]
    InvalidIdentity(#[source] grapt_types::IdError),
    #[error("selection is not an object")]
    NotAnObject,
    #[error("selection has missing or unknown coordinates")]
    InvalidCoordinates,
    #[error("selection identity is absent or oversized")]
    MissingOrOversizedId,
    #[error("selection summary plan is invalid")]
    InvalidPlan,
    #[error("selection preserved prefix bound is invalid")]
    InvalidPreservedPrefixUntil,
    #[error("selection compaction identity is invalid")]
    InvalidCompactionId,
    #[error("selection start is invalid")]
    InvalidStart,
    #[error("selection source head is invalid")]
    InvalidHead,
    #[error("selection server outcome is not an object")]
    ServerOutcomeNotAnObject,
    #[error("selection server outcome count is invalid")]
    InvalidServerCount,
    #[error("selection server token count is invalid")]
    InvalidTokenCount,
    #[error("selection server token count is missing")]
    MissingTokenCount,
    #[error("selection server ignored text is invalid")]
    InvalidIgnoredText,
    #[error("selection server fallback reason is invalid")]
    InvalidFallbackReason,
    #[error("selection server outcome is malformed")]
    MalformedServerOutcome,
    #[error("selection admission diagnosis is not an object")]
    AdmissionNotAnObject,
    #[error("selection admission diagnosis has missing or unknown fields")]
    InvalidAdmissionFields,
    #[error("selection admission diagnosis string is absent")]
    MissingAdmissionString,
    #[error("selection admission diagnosis number is absent")]
    MissingAdmissionNumber,
    #[error("selection admission trigger is unknown")]
    UnknownTrigger,
    #[error("selection admission estimate basis is unknown")]
    UnknownEstimateBasis,
    #[error("selection removed byte count exceeds this platform")]
    RemovedBytesOutOfRange(#[source] std::num::TryFromIntError),
    #[error("selection retained byte count exceeds this platform")]
    RetainedBytesOutOfRange(#[source] std::num::TryFromIntError),
}

#[cfg(test)]
impl From<SelectionDecodeError> for String {
    fn from(error: SelectionDecodeError) -> Self {
        error.to_string()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RetainedError {
    #[error("committed context is unreadable: {0}")]
    UnreadableContext(#[source] grapt_store::compaction::CompactionError),
    #[error("retained selection is malformed: {0}")]
    MalformedSelection(#[source] SelectionDecodeError),
    #[error("{0}")]
    UnreadableInput(#[source] grapt_session::inbox::InboxError),
    #[error("{0}")]
    ArtifactUnreadable(#[from] ArtifactReadError),
    #[error("committed context uses an unsupported retention policy")]
    UnsupportedPolicy,
    #[error("committed context has no deterministic selection")]
    MissingSelection,
    #[error("retained baseline and request context disagree with selection")]
    SelectionMismatch,
    #[error("retained selection exceeds its artifact bound")]
    SelectionTooLarge,
    #[error("retained selection does not bind the committed lineage")]
    ForeignLineage,
    #[error("retained context cannot be applied to an earlier input")]
    EarlierInput,
    #[error("compaction summary exceeds its artifact bound")]
    SummaryTooLarge,
    #[error("committed provider compaction is unreadable or invalid")]
    UnreadableProviderSummary,
    #[error("committed compaction summary is empty")]
    EmptySummary,
}

#[cfg(test)]
impl From<RetainedError> for String {
    fn from(error: RetainedError) -> Self {
        error.to_string()
    }
}

#[cfg(test)]
mod tests;

/// Public path label; the stored summary stays unchanged for model replay.
pub fn se_summary_notice(text: &str, deterministic: bool) -> String {
    if deterministic {
        format!("[The model could not summarize this conversation. Grapt continued with a limited checkpoint. Earlier details remain in session history.]\n{text}")
    } else {
        format!("[Compacted with Grapt summary.]\n{text}")
    }
}

/// The public text of a provider compaction: the fact and its counts, never
/// its opaque content.
pub fn provider_notice(items: usize, tokens: (Option<u64>, Option<u64>)) -> String {
    let count = |tokens: Option<u64>| {
        tokens.map_or_else(|| "unreported".to_owned(), |count| count.to_string())
    };
    format!(
        "[Compacted by the provider: {items} opaque item(s) from {} input tokens, {} output tokens. The history it covered is kept and recoverable with the history tool.]",
        count(tokens.0),
        count(tokens.1)
    )
}

/// The public fact, item count and usage of a committed provider compaction.
pub fn provider_compaction_notice(
    artifacts: &FilesystemArtifactStore,
    descriptor: &grapt_types::CompactionDescriptor,
) -> Result<String, ProviderCompactionNoticeError> {
    let grapt_types::RetainedHistory::DeterministicSelection {
        descriptor: selection,
    } = descriptor.retained()
    else {
        return Err(ProviderCompactionNoticeError::MissingSelection);
    };
    if selection.length() > MAX_SELECTION_BYTES {
        return Err(ProviderCompactionNoticeError::SelectionTooLarge);
    }
    let text = super::artifact_reads::read_text(
        artifacts,
        selection,
        grapt_types::CaptureDisposition::Complete,
        "selection",
    )?;
    match Selection::decode(text.as_str())?.server {
        Some(ServerOutcome::Committed {
            items,
            input_tokens,
            output_tokens,
            ..
        }) => Ok(provider_notice(items, (input_tokens, output_tokens))),
        Some(ServerOutcome::Fallback { .. }) | None => {
            Err(ProviderCompactionNoticeError::MissingCommittedRecord)
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderCompactionNoticeError {
    #[error("provider compaction has no deterministic selection")]
    MissingSelection,
    #[error("provider compaction selection exceeds its bound")]
    SelectionTooLarge,
    #[error("provider compaction has no committed record")]
    MissingCommittedRecord,
    #[error("{0}")]
    ArtifactUnreadable(#[from] super::artifact_reads::ArtifactReadError),
    #[error("{0}")]
    InvalidSelection(#[from] SelectionDecodeError),
}
