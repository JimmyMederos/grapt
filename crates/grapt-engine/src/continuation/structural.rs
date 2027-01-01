//! Structural continuation bounds and summary-window floor discovery.

use grapt_provider::MAX_CODEX_TOOL_TEXT_BYTES;
use grapt_session::inbox::{ExposedStore, Inbox};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::session_event_queries::boundary::{
    self, DeclaredBytesKind, DeclaredBytesLimit, DeclaredBytesOver, PreviewBudget, Probe,
};
use grapt_types::{EventSeq, MessageId, SessionId};

use crate::continuation::recent;
use crate::continuation::retained;
use crate::continuation::rows::{
    ContextBytes, MAX_CONTEXT_BYTES, MAX_CONTEXT_IMAGE_BYTES, MAX_CONTEXT_ITEMS,
    MAX_CONTINUATION_ROWS, MAX_REQUEST_IMAGES,
};

/// Structural prefix/replay/current-input overhead charged beside a tail read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StructuralOverhead {
    pub bytes: ContextBytes,
    pub items: usize,
}

/// One structural bound violation observed before reading full payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StructuralAdmission {
    pub seq: EventSeq,
    pub observed: u64,
    pub limit: u64,
}

/// Where reads of the history since the retained cut begin: the cut, or
/// the summary floor when that lies later.
pub fn read_from(
    retained: Option<&retained::RetainedContext>,
    summary_floor: Option<EventSeq>,
) -> Option<EventSeq> {
    let cut = retained.map(|context| context.from);
    match (cut, summary_floor) {
        (Some(cut), Some(floor)) if floor.value() > cut.value() => Some(floor),
        (None, floor) => floor,
        (cut, _) => cut,
    }
}

/// The start of the newest window the bounded reads serve, when the
/// history since the retained cut is past them. A summary quotes that
/// window; what lies before it was already carried by the previous
/// summary or is dropped, oldest first, as a prior-art compactor drops
/// the oldest item of an input that does not fit. The window opens on an
/// input, so it never begins inside an exchange. `None` when the whole
/// history since the cut fits.
pub fn summary_window_floor_at<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    input: &MessageId,
    preview_budget: Option<PreviewBudget<'_>>,
) -> Result<Option<EventSeq>, StructuralReadError> {
    let retained = retained::RetainedContext::load(inbox, artifacts, session, input)?;
    let from = retained.as_ref().map(|context| context.from);
    if structural_admission_from(inbox, artifacts, session, from, preview_budget)?.is_none() {
        return Ok(None);
    }
    let head = grapt_store::session_event_queries::bounds::head(inbox.store(), session)?
        .ok_or(StructuralReadError::MissingHistory)?
        .value();
    let fits = |start: u64| -> Result<bool, StructuralReadError> {
        structural_admission_from(
            inbox,
            artifacts,
            session,
            Some(EventSeq::new(start)),
            preview_budget,
        )
        .map(|over| over.is_none())
    };
    // `lo` does not fit, `hi` does: the smallest start that fits.
    let (mut lo, mut hi) = (from.map_or(0, EventSeq::value), head);
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if fits(mid)? {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    boundary::exchange_start_at_or_after(inbox.store(), session, EventSeq::new(hi))?
        .map(Some)
        .ok_or(StructuralReadError::NoFittingExchange)
}

/// The first structural bound violation from the active read start, if any.
pub fn structural_admission<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    input: &MessageId,
    summary_floor: Option<EventSeq>,
    preview_budget: Option<PreviewBudget<'_>>,
) -> Result<Option<StructuralAdmission>, StructuralReadError> {
    let retained = retained::RetainedContext::load(inbox, artifacts, session, input)?;
    let from = read_from(retained.as_ref(), summary_floor);
    structural_admission_from(inbox, artifacts, session, from, preview_budget)
}

/// Locate the first row from `from` that exceeds any continuation read bound.
/// Each indexed probe observes the first over-bound row directly; absence
/// means that family fits, never that a full page was assumed complete.
fn structural_admission_from<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    from: Option<EventSeq>,
    preview_budget: Option<PreviewBudget<'_>>,
) -> Result<Option<StructuralAdmission>, StructuralReadError> {
    structural_admission_from_with_overhead(
        inbox,
        artifacts,
        session,
        from,
        preview_budget,
        StructuralOverhead::default(),
    )
}

fn overhead_admission(
    from: Option<EventSeq>,
    overhead: StructuralOverhead,
) -> Option<StructuralAdmission> {
    let at = |observed: usize, limit: usize| StructuralAdmission {
        seq: from.unwrap_or_else(|| EventSeq::new(0)),
        observed: u64::try_from(observed).unwrap_or(u64::MAX),
        limit: u64::try_from(limit).unwrap_or(u64::MAX),
    };
    if overhead.bytes.text > MAX_CONTEXT_BYTES {
        Some(at(overhead.bytes.text, MAX_CONTEXT_BYTES))
    } else if overhead.bytes.images > MAX_CONTEXT_IMAGE_BYTES {
        Some(at(overhead.bytes.images, MAX_CONTEXT_IMAGE_BYTES))
    } else if overhead.bytes.image_count > MAX_REQUEST_IMAGES {
        Some(at(overhead.bytes.image_count, MAX_REQUEST_IMAGES))
    } else if overhead.items > MAX_CONTEXT_ITEMS {
        Some(at(overhead.items, MAX_CONTEXT_ITEMS))
    } else {
        None
    }
}

/// Whether the durable tail `[from, ∞)` together with `overhead` prefix,
/// replay, and current-input charges fits every structural continuation bound.
pub fn structural_admission_from_with_overhead<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    from: Option<EventSeq>,
    preview_budget: Option<PreviewBudget<'_>>,
    overhead: StructuralOverhead,
) -> Result<Option<StructuralAdmission>, StructuralReadError> {
    if let Some(admission) = overhead_admission(from, overhead) {
        return Ok(Some(admission));
    }
    // Each probe counts at least every row its reader reads, so a window
    // past a read's bound compacts before that read would refuse. The
    // probes ignore history visibility, which only ever counts more.
    let probe = |family, limit| boundary::first_over(inbox.store(), session, from, family, limit);
    let rows = MAX_CONTINUATION_ROWS;
    let tool = probe(Probe::Tool, grapt_session::MAX_TOOL_CALL_PAGE_ROWS)?;
    let permission = probe(Probe::Permission, rows)?;
    let identity = probe(Probe::ToolIdentity, rows)?;
    let terminal = probe(Probe::ToolTerminal, rows)?;
    let item = probe(
        Probe::ContextItem,
        MAX_CONTEXT_ITEMS.saturating_sub(overhead.items),
    )?;
    // The promoted page reads human and synthetic inputs alike.
    let promoted = probe(Probe::Promoted, rows)?;
    let agent_mail = probe(
        Probe::AgentMail,
        grapt_session::inbox::operation_mail::MAX_PRESENTED_ROWS,
    )?;
    let mail = probe(Probe::Mail, rows)?;
    let event = probe(Probe::Event, grapt_session::MAX_HISTORY_ROWS)?;
    let event_bytes = probe(Probe::EventBytes, grapt_session::MAX_HISTORY_DATA_BYTES)?;
    let declared = declared_bytes_over_limits(
        inbox,
        artifacts,
        session,
        from,
        None,
        DeclaredBytesLimit {
            cap: MAX_CODEX_TOOL_TEXT_BYTES,
            text: MAX_CONTEXT_BYTES.saturating_sub(overhead.bytes.text),
            images: MAX_CONTEXT_IMAGE_BYTES.saturating_sub(overhead.bytes.images),
            image_count: MAX_REQUEST_IMAGES.saturating_sub(overhead.bytes.image_count),
        },
        preview_budget,
    )?;
    let (declared_seq, declared_limit) = match declared {
        Some(DeclaredBytesOver { seq, kind }) => (
            Some(seq),
            match kind {
                DeclaredBytesKind::Text => MAX_CONTEXT_BYTES,
                DeclaredBytesKind::Images => MAX_CONTEXT_IMAGE_BYTES,
                DeclaredBytesKind::ImageCount => MAX_REQUEST_IMAGES,
            },
        ),
        None => (None, MAX_CONTEXT_BYTES),
    };
    let limits = [
        (tool, rows),
        (permission, rows),
        (identity, rows),
        (terminal, rows),
        (item, MAX_CONTEXT_ITEMS),
        (promoted, rows),
        (
            agent_mail,
            grapt_session::inbox::operation_mail::MAX_PRESENTED_ROWS,
        ),
        (mail, rows),
        (event, grapt_session::MAX_HISTORY_ROWS),
        (event_bytes, grapt_session::MAX_HISTORY_DATA_BYTES),
        (declared_seq, declared_limit),
    ];
    Ok(limits
        .into_iter()
        .filter_map(|(seq, limit)| seq.map(|seq| (seq, limit)))
        .min_by_key(|(seq, _)| seq.value())
        .map(|(seq, limit)| {
            let limit = u64::try_from(limit).unwrap_or(u64::MAX);
            StructuralAdmission {
                seq,
                observed: limit.saturating_add(1),
                limit,
            }
        }))
}

/// Whether `boundary` is a promoted input boundary in `session`.
pub fn is_promoted_boundary<S: ExposedStore>(
    inbox: &Inbox<S>,
    session: &SessionId,
    boundary: EventSeq,
) -> Result<bool, StructuralReadError> {
    boundary::is_promoted(inbox.store(), session, boundary).map_err(StructuralReadError::from)
}

/// Whether `boundary` is an assistant message opening in `session` with no
/// tool call in `[from, boundary)` whose terminal lands at or after `boundary`.
pub fn is_complete_assistant_boundary<S: ExposedStore>(
    inbox: &Inbox<S>,
    session: &SessionId,
    from: Option<EventSeq>,
    boundary: EventSeq,
) -> Result<bool, StructuralReadError> {
    if !boundary::is_assistant_opening(inbox.store(), session, boundary)? {
        return Ok(false);
    }
    Ok(boundary::split_exchange_opening(inbox.store(), session, from, boundary)?.is_none())
}

/// Find the newest complete-history boundary before a failed window.
pub fn preceding_summary_cut<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    input: &MessageId,
    summary_floor: Option<EventSeq>,
    before: Option<EventSeq>,
) -> Result<Option<EventSeq>, StructuralReadError> {
    let retained = retained::RetainedContext::load(inbox, artifacts, session, input)?;
    let from = read_from(retained.as_ref(), summary_floor);
    let assistant = boundary::latest_assistant_opening(inbox.store(), session, from, before)?;
    let current = inbox
        .promoted_input(session, input)
        .map_err(StructuralReadError::UnreadableInput)?;
    let current = EventSeq::new(current.seq);
    let current = (from.is_none_or(|from| current >= from)
        && current.value() < before.map_or(i64::MAX as u64, EventSeq::value))
    .then_some(current);
    Ok(assistant.into_iter().chain(current).max())
}

/// The structural boundary as a summary window may end at it. A bound
/// inside an assistant exchange, past one of its calls but not past that
/// call's output, would keep the call and lose the output (SC-REL-08), so
/// it moves back to the exchange's opening and the whole exchange stays in
/// the exact retained history. Any other bound is returned unchanged.
pub fn summary_boundary<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    input: &MessageId,
    summary_floor: Option<EventSeq>,
    preview_budget: Option<PreviewBudget<'_>>,
) -> Result<Option<EventSeq>, StructuralReadError> {
    let Some(bound) = structural_admission(
        inbox,
        artifacts,
        session,
        input,
        summary_floor,
        preview_budget,
    )?
    .map(|admission| admission.seq) else {
        return Ok(None);
    };
    let retained = retained::RetainedContext::load(inbox, artifacts, session, input)?;
    let from = read_from(retained.as_ref(), summary_floor);
    let opening = boundary::split_exchange_opening(inbox.store(), session, from, bound)?;
    Ok(Some(opening.unwrap_or(bound)))
}

/// The first row at which the content a request over `[from, until)` reads
/// passes [`MAX_CONTEXT_BYTES`] (text), [`MAX_CONTEXT_IMAGE_BYTES`] (image
/// bytes), or [`MAX_REQUEST_IMAGES`] (image count), charging tool arguments,
/// unpreviewed text tool outputs, failure details, and text payloads against
/// text bytes, previewed local tool terminals at the preview budget cap, and
/// `view_image` / multimodal `read` image outputs and declared user image
/// receipts against image bytes and count. Normal in-bound turns read zero
/// artifacts; completed local `read` terminals perform a lazy bounded 64 KiB
/// chunk-0 peek only when text, image bytes plus pending reads, or image count
/// plus pending reads would cross a limit.
pub fn declared_bytes_over<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    from: Option<EventSeq>,
    until: Option<EventSeq>,
    preview_budget: Option<PreviewBudget<'_>>,
) -> Result<Option<DeclaredBytesOver>, StructuralReadError> {
    declared_bytes_over_limits(
        inbox,
        artifacts,
        session,
        from,
        until,
        DeclaredBytesLimit {
            cap: MAX_CODEX_TOOL_TEXT_BYTES,
            text: MAX_CONTEXT_BYTES,
            images: MAX_CONTEXT_IMAGE_BYTES,
            image_count: MAX_REQUEST_IMAGES,
        },
        preview_budget,
    )
}

const IMAGE_RECEIPT_PREFIX: &[u8] = b"{\"kind\":\"secode-image-v1\"";
const IMAGE_RECEIPT_PEEK_CHUNK_BYTES: u64 = 64 * 1024;

/// Whether a completed tool output is an image receipt, by its first bytes.
pub fn is_image_receipt_artifact(
    artifacts: &FilesystemArtifactStore,
    artifact: &grapt_types::ToolTerminalArtifact,
    cap: usize,
) -> bool {
    use grapt_store::artifact::{ArtifactStore as _, ReadBudget};
    if !artifact.disposition().is_complete() {
        return false;
    }
    let reference = artifact.reference();
    let len = reference.length();
    if len < IMAGE_RECEIPT_PREFIX.len() as u64 || len > cap as u64 {
        return false;
    }
    let Some(budget) = ReadBudget::new(IMAGE_RECEIPT_PEEK_CHUNK_BYTES) else {
        return false;
    };
    artifacts
        .fetch(reference, 0, budget)
        .is_ok_and(|page| page.bytes().starts_with(IMAGE_RECEIPT_PREFIX))
}

fn declared_bytes_over_limits<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    from: Option<EventSeq>,
    until: Option<EventSeq>,
    limits: DeclaredBytesLimit,
    preview_budget: Option<PreviewBudget<'_>>,
) -> Result<Option<DeclaredBytesOver>, StructuralReadError> {
    let check_read = |artifact: &grapt_types::ToolTerminalArtifact| {
        is_image_receipt_artifact(artifacts, artifact, MAX_CODEX_TOOL_TEXT_BYTES)
    };
    boundary::declared_bytes_over(
        inbox.store(),
        session,
        from,
        until,
        limits,
        preview_budget,
        Some(&check_read),
    )
    .map_err(StructuralReadError::from)
}

/// Every structural bound must mirror the read it guards; the agent-mail
/// read lives in another crate, so its equality is checked here.
const _: () =
    assert!(grapt_session::inbox::operation_mail::MAX_PRESENTED_ROWS == MAX_CONTINUATION_ROWS);
/// A compaction reads its whole window through the recent projection, which
/// must hold every row the history fold it summarizes may hold.
const _: () = assert!(grapt_session::MAX_HISTORY_ROWS < recent::MAX_RECENT_WINDOW_ROWS);

#[derive(Debug, thiserror::Error)]
pub enum StructuralReadError {
    #[error("{0}")]
    UnreadableInput(#[source] grapt_session::inbox::InboxError),
    #[error("{0}")]
    QueryFailed(#[from] grapt_store::session_event_queries::SessionQueryError),
    #[error("{0}")]
    UnreadableRetained(#[from] retained::RetainedError),
    #[error("{0}")]
    ReadFailed(#[source] grapt_store::gateway::GatewayError),
    #[error("summary window has no history")]
    MissingHistory,
    #[error("no whole exchange fits the bounds a summary can read")]
    NoFittingExchange,
}

impl From<StructuralReadError> for grapt_runtime::PlanRefusal {
    fn from(error: StructuralReadError) -> Self {
        Self::from(error.to_string())
    }
}
