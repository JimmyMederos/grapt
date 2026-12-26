//! Last-resort and tight-ceiling context shortening passes.
use super::{is_user, reads_history, ContextTrimError, Provenance};
use crate::continuation::admission::{input, input_mut};
use grapt_provider::{CodexInputItem, InputMessage, MessageRole, ProviderRequest};
use std::collections::BTreeSet;

/// Shorten a committed summary in `start..end` when the projected request
/// still exceeds `limit`, leaving the stored summary intact for later use.
pub(super) fn shorten_summary_if_present(
    request: &mut ProviderRequest,
    summary_at: Option<usize>,
    encoding: &grapt_provider::RequestEncoding,
    limit: u64,
    after: u64,
) -> Result<u64, ContextTrimError> {
    let Some(index) = summary_at else {
        return Ok(after);
    };
    let reads_history = reads_history(request);
    let marker = if reads_history {
        "\n[Summary shortened to fit. Use read_history for omitted details.]"
    } else {
        "\n[Summary shortened to fit. Omitted details stay in durable session history.]"
    };
    let excess = usize::try_from(after - limit).unwrap_or(usize::MAX);
    if let CodexInputItem::Message(message) = &mut input_mut(request)[index] {
        let text = &mut message.content;
        let keep = text
            .len()
            .saturating_sub(excess)
            .saturating_sub(marker.len() + 1);
        let kept = text.floor_char_boundary(keep);
        if kept + marker.len() < text.len() {
            text.truncate(kept);
            text.push_str(marker);
        }
    }
    Ok(encoding.estimate(request)?)
}

/// What a projection still over `limit` sheds last, as a gateway's body
/// limit can demand: first any provider compaction in `start..end`; then each
/// recovery reference, which only names coordinates read_history can list
/// again, as its label alone; then the longest retained objectives and
/// history mail ([`Provenance`]), text or image-bearing. A retained
/// objective, or a large agent message, can alone hold a request over the
/// limit, and no request at all goes out while it stays whole. Each keeps
/// its opening and close, where mail names its durable message, around a
/// notice; the durable message is unchanged. Live users and steers, the
/// current input and the last `mail` items, which their plan sized to fit,
/// are never shortened. Also how many items it removed from `start..end`.
pub(super) fn last_resorts(
    request: &mut ProviderRequest,
    (start, end, mail): (usize, usize, usize),
    provenance: &mut Provenance,
    encoding: &grapt_provider::RequestEncoding,
    limit: u64,
    mut after: u64,
) -> Result<(u64, Vec<usize>), ContextTrimError> {
    // A committed provider compaction that no longer fits is never part of
    // an omissible exchange; the history it stood for is still durable. Only
    // a trimmed retry replaces it, so it cannot hold the Session over its
    // bound for good. A small item can encode smaller than the notice that
    // would stand for it: it is replaced only where that strictly shrinks the
    // request, so no projection, the floor included, grows from it.
    let mut omitted = request.clone();
    let mut gone = omit_provider_compactions(&mut omitted, start, end);
    let smaller = encoding.estimate(&omitted)?;
    if smaller < after {
        *request = omitted;
        after = smaller;
        *provenance = provenance.moved(|at| {
            (gone.binary_search(&at).is_err()).then(|| at - gone.partition_point(|g| *g < at))
        });
    } else {
        gone.clear();
    }
    if after <= limit {
        return Ok((after, gone));
    }
    let after = shorten_references(request, &provenance.references, encoding)?;
    if after <= limit {
        return Ok((after, gone));
    }
    let tail = input(request).len().saturating_sub(mail);
    let shortened: BTreeSet<usize> = provenance
        .retained
        .union(&provenance.mail)
        .copied()
        .collect();
    let shortened: Vec<usize> = shortened.into_iter().filter(|at| *at < tail).collect();
    Ok((
        shorten_users(request, &shortened, encoding, limit, after)?,
        gone,
    ))
}

/// Ultra-tight gateway fallback when dropping all complete exchanges and
/// standard shortening still exceed `limit`: shrink the trim label, compact
/// presented history mail to its retrieval stub, drop proven historical failed
/// prompts, drop recovery references and summary, and compact retained
/// objectives — strictly inside `history_start..end`, never touching live
/// steers, the current input, or current-turn pending mail.
pub(super) fn tight_last_resorts(
    request: &mut ProviderRequest,
    (history_start, mut end, mail): (usize, usize, usize),
    provenance: &mut Provenance,
    mut summary_at: Option<usize>,
    encoding: &grapt_provider::RequestEncoding,
    limit: u64,
    mut after: u64,
) -> Result<(u64, usize), ContextTrimError> {
    const COMPACT_TRIM_LABEL: &str = "Context trimmed: durable history is intact.";
    if let Some(CodexInputItem::Message(message)) = input_mut(request).get_mut(history_start) {
        if message.role == MessageRole::System && message.content.len() > COMPACT_TRIM_LABEL.len() {
            message.content = COMPACT_TRIM_LABEL.to_owned();
            after = encoding.estimate(request)?;
        }
    }
    if after <= limit {
        return Ok((after, end));
    }
    after = compact_history_mail(
        request,
        (history_start + 1, end, mail),
        &provenance.mail,
        encoding,
        limit,
        after,
    )?;
    if after <= limit {
        return Ok((after, end));
    }
    let start = history_start + 1;
    let primary = provenance.primary_objective(input(request), start, end);
    let failed: Vec<usize> = provenance
        .failed
        .iter()
        .copied()
        .filter(|&at| at >= start && at < end && Some(at) != primary)
        .collect();
    for index in failed.into_iter().rev() {
        if after <= limit {
            break;
        }
        if is_user(&input(request)[index]) {
            remove_item(request, provenance, &mut summary_at, index, &mut end);
            after = encoding.estimate(request)?;
        }
    }
    if after <= limit {
        return Ok((after, end));
    }
    (after, _) = drop_verified_evidence(
        request,
        (start, &mut end),
        provenance,
        &mut summary_at,
        encoding,
        (limit, after),
    )?;
    if after <= limit {
        return Ok((after, end));
    }
    after = drop_recovery_references(
        request,
        (start, &mut end),
        provenance,
        &mut summary_at,
        encoding,
        (limit, after),
    )?;
    if after > limit {
        if let Some(index) = summary_at.filter(|&at| at >= start && at < end) {
            remove_item(request, provenance, &mut summary_at, index, &mut end);
            after = encoding.estimate(request)?;
        }
    }
    if after > limit {
        // Recompute the governing objective by durable origin AFTER all item
        // removals above so shifted indices never expose it. Never overwrite
        // or drop the governing objective, live policy/instruction updates,
        // active current input, or complete current-turn tool pairs (`>= end`).
        // Compact secondary retained inputs newest-first (`.rev()`).
        const COMPACT_OBJECTIVE: &str =
            "[Earlier prompt omitted to fit; durable history is intact.]";
        let tail = input(request).len().saturating_sub(mail);
        let bound = end.min(tail);
        let primary = provenance.primary_objective(input(request), start, bound);
        let retained: Vec<usize> = provenance
            .retained
            .iter()
            .copied()
            .filter(|&at| at >= start && at < bound && Some(at) != primary)
            .collect();
        for index in retained.into_iter().rev() {
            if after <= limit {
                break;
            }
            if shorten_user_item(&mut input_mut(request)[index], COMPACT_OBJECTIVE) {
                after = encoding.estimate(request)?;
            }
        }
    }
    Ok((after, end))
}

pub(super) fn drop_verified_evidence(
    request: &mut ProviderRequest,
    (start, end): (usize, &mut usize),
    provenance: &mut Provenance,
    summary_at: &mut Option<usize>,
    encoding: &grapt_provider::RequestEncoding,
    (limit, mut after): (u64, u64),
) -> Result<(u64, Vec<usize>), ContextTrimError> {
    let evidence: Vec<usize> = provenance
        .verified_evidence
        .iter()
        .copied()
        .filter(|&at| at >= start && at < *end)
        .collect();
    let mut gone = Vec::new();
    for index in evidence.into_iter().rev() {
        if after <= limit {
            break;
        }
        if matches!(
            input(request).get(index),
            Some(CodexInputItem::Message(message))
                if message.role == MessageRole::User
                    && message
                        .content
                        .starts_with(grapt_engine::continuation::evidence_rehydration::EVIDENCE_LABEL)
        ) {
            remove_item(request, provenance, summary_at, index, end);
            gone.push(index);
            after = encoding.estimate(request)?;
        }
    }
    gone.reverse();
    Ok((after, gone))
}

fn drop_recovery_references(
    request: &mut ProviderRequest,
    (start, end): (usize, &mut usize),
    provenance: &mut Provenance,
    summary_at: &mut Option<usize>,
    encoding: &grapt_provider::RequestEncoding,
    (limit, mut after): (u64, u64),
) -> Result<u64, ContextTrimError> {
    let refs: Vec<usize> = provenance
        .references
        .iter()
        .copied()
        .filter(|&at| at >= start && at < *end)
        .collect();
    for index in refs.into_iter().rev() {
        if after <= limit {
            break;
        }
        if matches!(
            input(request).get(index),
            Some(CodexInputItem::Message(message))
                if message.role == MessageRole::Assistant
                    && message
                        .content
                        .starts_with(grapt_engine::continuation::recovery_reference::REFERENCE_LABEL)
        ) {
            remove_item(request, provenance, summary_at, index, end);
            after = encoding.estimate(request)?;
        }
    }
    Ok(after)
}

fn remove_item(
    request: &mut ProviderRequest,
    provenance: &mut Provenance,
    summary_at: &mut Option<usize>,
    index: usize,
    end: &mut usize,
) {
    input_mut(request).remove(index);
    *end -= 1;
    *summary_at = summary_at.and_then(|at| match at {
        at if at < index => Some(at),
        at if at > index => Some(at - 1),
        _ => None,
    });
    *provenance = provenance.moved(|at| match at {
        at if at < index => Some(at),
        at if at > index => Some(at - 1),
        _ => None,
    });
}

fn compact_history_mail(
    request: &mut ProviderRequest,
    (start, end, mail): (usize, usize, usize),
    history_mail: &BTreeSet<usize>,
    encoding: &grapt_provider::RequestEncoding,
    limit: u64,
    mut after: u64,
) -> Result<u64, ContextTrimError> {
    let reads = reads_history(request);
    let tail = input(request).len().saturating_sub(mail);
    for &index in history_mail {
        if after <= limit {
            break;
        }
        if index < start || index >= end || index >= tail {
            continue;
        }
        let Some(text) = input(request).get(index).and_then(user_text) else {
            continue;
        };
        let compact = if reads {
            if is_authentic_mail_reference(text) {
                continue;
            }
            match authentic_mail_footer(text) {
                Some(footer) => format!("[Agent mail omitted to fit. {footer}]"),
                None => "[Agent mail omitted to fit. Use read_history.]".to_owned(),
            }
        } else {
            "[Agent mail omitted to fit; kept in durable history.]".to_owned()
        };
        if shorten_user_item(&mut input_mut(request)[index], &compact) {
            after = encoding.estimate(request)?;
        }
    }
    Ok(after)
}

/// True when `text` is already a canonical zero-body mail retrieval reference
/// (`quote_reference`) naming the private message ID for `read_history`.
fn is_authentic_mail_reference(text: &str) -> bool {
    const REF_PREFIX: &str = "[Agent mail omitted to fit: ";
    const REF_MID: &str = " bytes. Fetch via read_history ";
    const REF_SUFFIX: &str = " (follow nextOffset).]";
    // Validated message IDs reach 512 bytes; allow headroom for the fixed framing.
    const MAX_REF_BYTES: usize = 700;
    if text.len() > MAX_REF_BYTES || text.contains('\n') {
        return false;
    }
    let Some(rest) = text.strip_prefix(REF_PREFIX) else {
        return false;
    };
    let Some((bytes, tail)) = rest.split_once(REF_MID) else {
        return false;
    };
    if bytes.is_empty() || !bytes.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Some(json_str) = tail.strip_suffix(REF_SUFFIX) else {
        return false;
    };
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(json_str)
    else {
        return false;
    };
    map.len() == 1
        && map
            .get("message")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|id| id.parse::<grapt_types::MessageId>().is_ok())
}

/// Extract the harness-generated `read_history` footer from a presented mail
/// excerpt, ignoring any similar substring inside untrusted message text.
fn authentic_mail_footer(text: &str) -> Option<&str> {
    const FOOTER_PREFIX: &str = "\nFull message via read_history {\"message\":";
    const FOOTER_SUFFIX: &str = "(follow nextOffset).";
    // Validated message IDs reach 512 bytes; allow headroom for the fixed framing.
    const MAX_FOOTER_BYTES: usize = 640;
    let pos = text.rfind(FOOTER_PREFIX)?;
    let footer = text[pos + 1..].trim();
    (footer.ends_with(FOOTER_SUFFIX) && footer.len() <= MAX_FOOTER_BYTES && !footer.contains('\n'))
        .then_some(footer)
}

fn shorten_user_item(item: &mut CodexInputItem, replacement: &str) -> bool {
    match item {
        CodexInputItem::Message(message)
            if message.role == MessageRole::User && replacement.len() < message.content.len() =>
        {
            message.content = replacement.to_owned();
            true
        }
        CodexInputItem::ImageUser { text, .. } if replacement.len() < text.as_str().len() => {
            if let Ok(shortened) = grapt_provider::CodexToolText::try_new(replacement.to_owned()) {
                *text = shortened;
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

/// Replace each recovery reference at `references`, positions known by the
/// compaction that placed them, with its label.
fn shorten_references(
    request: &mut ProviderRequest,
    references: &BTreeSet<usize>,
    encoding: &grapt_provider::RequestEncoding,
) -> Result<u64, ContextTrimError> {
    use grapt_engine::continuation::recovery_reference::REFERENCE_LABEL;
    let rows = input_mut(request);
    for &index in references {
        if let Some(CodexInputItem::Message(message)) = rows.get_mut(index) {
            if message.role == MessageRole::Assistant
                && message.content.starts_with(REFERENCE_LABEL)
            {
                let replacement = format!("{REFERENCE_LABEL} omitted to fit this request.");
                if replacement.len() < message.content.len() {
                    message.content = replacement;
                }
            }
        }
    }
    Ok(encoding.estimate(request)?)
}

/// Shorten the longest of the user items at `marked`, longest first, until
/// `request` comes within `limit` or none is left worth shortening. An
/// image-bearing objective keeps its images; only its text is shortened.
fn shorten_users(
    request: &mut ProviderRequest,
    marked: &[usize],
    encoding: &grapt_provider::RequestEncoding,
    limit: u64,
    mut after: u64,
) -> Result<u64, ContextTrimError> {
    const KEPT: usize = 128;
    let reads_history = reads_history(request);
    let notice = |omitted: usize| {
        if reads_history {
            format!("\n[{omitted} bytes of this message are omitted to fit this request. Use read_history to retrieve it whole.]\n")
        } else {
            format!("\n[{omitted} bytes of this message are omitted to fit this request. It stays whole in durable session history, which no tool in this request reads.]\n")
        }
    };
    let rows = input(request);
    let tail_keep =
        |text: &str| KEPT.max(authentic_mail_footer(text).map_or(0, |footer| footer.len() + 1));
    let mut long: Vec<_> = marked
        .iter()
        .filter_map(|index| {
            let text = user_text(rows.get(*index)?)?;
            if reads_history && is_authentic_mail_reference(text) {
                return None;
            }
            let min_len = 2 * KEPT + 2 * tail_keep(text) + notice(text.len()).len();
            (text.len() > min_len).then_some((text.len(), *index))
        })
        .collect();
    long.sort_unstable_by(|left, right| right.cmp(left));
    for (_, index) in long {
        if after <= limit {
            break;
        }
        let shorten = |text: &str| {
            let head = text.floor_char_boundary(KEPT);
            let tail = text.ceil_char_boundary(text.len().saturating_sub(tail_keep(text)));
            format!("{}{}{}", &text[..head], notice(tail - head), &text[tail..])
        };
        match &mut input_mut(request)[index] {
            CodexInputItem::Message(message) => message.content = shorten(&message.content),
            CodexInputItem::ImageUser { text, .. } => {
                if let Ok(shortened) =
                    grapt_provider::CodexToolText::try_new(shorten(text.as_str()))
                {
                    *text = shortened;
                }
            }
            _ => continue,
        }
        after = encoding.estimate(request)?;
    }
    Ok(after)
}

/// The text of a user item: a message, or an image-bearing input's prose.
fn user_text(item: &CodexInputItem) -> Option<&str> {
    match item {
        CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content,
        }) => Some(content),
        CodexInputItem::ImageUser { text, .. } => Some(text.as_str()),
        _ => None,
    }
}

/// Replace the provider compaction items in `start..end` with one notice,
/// which names `read_history` only where the request offers it; the
/// positions of the items removed past that notice, ascending.
pub(super) fn omit_provider_compactions(
    request: &mut ProviderRequest,
    start: usize,
    end: usize,
) -> Vec<usize> {
    const OMITTED: &str = "[Earlier history the provider compacted is omitted: its compaction item no longer fits this request.";
    let notice = if reads_history(request) {
        format!("{OMITTED} Use read_history to inspect that history.]")
    } else {
        format!("{OMITTED} That history stays in durable session history, which no tool in this request reads.]")
    };
    let rows = input_mut(request);
    let mut end = end.min(rows.len());
    let (mut index, mut noticed, mut gone) = (start, false, Vec::new());
    while index < end {
        if !matches!(&rows[index], CodexInputItem::ProviderReplay(replay) if replay.is_responses_compaction())
        {
            index += 1;
        } else if noticed {
            rows.remove(index);
            gone.push(index + gone.len());
            end -= 1;
        } else {
            rows[index] = CodexInputItem::Message(InputMessage {
                role: MessageRole::User,
                content: notice.clone(),
            });
            (index, noticed) = (index + 1, true);
        }
    }
    gone
}

/// Last-resort trim when dropping older completed exchanges and shortening any
/// summary still exceeds `limit`: replace only proven failed historical user
/// inputs (`trimmable_failed`, never live steers or the initial task anchor)
/// with a short recovery notice, which names `read_history` only where the
/// request offers it.
pub(super) fn omit_failed_trimmable_users(
    request: &mut ProviderRequest,
    (start, end): (usize, usize),
    provenance: &Provenance,
    encoding: &grapt_provider::RequestEncoding,
    limit: u64,
    mut after: u64,
) -> Result<u64, ContextTrimError> {
    let notice = if reads_history(request) {
        "[Earlier user input omitted to fit after compaction made no progress. Use read_history to inspect it.]"
    } else {
        "[Earlier user input omitted to fit after compaction made no progress. It stays in durable session history.]"
    };
    let primary = provenance.primary_objective(input(request), start, end);
    for &index in &provenance.failed {
        if after <= limit {
            break;
        }
        if index < start || index >= end || Some(index) == primary {
            continue;
        }
        let item = &mut input_mut(request)[index];
        if !is_user(item)
            || matches!(
                item,
                CodexInputItem::Message(message) if message.content.len() <= notice.len()
            )
        {
            continue;
        }
        *item = CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content: notice.into(),
        });
        after = encoding.estimate(request)?;
    }
    Ok(after)
}
