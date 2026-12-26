//! Historical user messages before the summary, selected newest first.
//!
//! Copyright 2025 OpenAI, Apache-2.0.
//! A message that cannot fit is omitted whole. One past its own share keeps
//! its opening and names the durable original.

use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
use grapt_session::inbox::{ExposedStore, Inbox};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_types::{EventSeq, MessageId, SessionId};

use super::protected_minimum::{
    self, shortened_note, ProtectedMinimumError, SelectionBudget, SHORTENED_NOTE,
};
use super::retained_facts::{self, RetainedFactsError};
use super::tool_outputs::ToolOutputFormatHost;
use super::user_input;

/// Retention heuristic, not provider-reported usage. One local
/// token is four UTF-8 bytes, rounded up per message. Full request admission
/// independently uses its conservative calibrated bound. This deterministic
/// rule is versioned with the descriptor, not with volatile calibration, so
/// restart, later requests and inherited history select identical bytes.
const USER_TOKENS: usize = 4096;

/// The least [`user_bytes`] allows one retained input: a quarter of
/// [`USER_TOKENS`] at its four bytes per token.
const MIN_USER_BYTES: usize = USER_TOKENS;

/// The most one retained input carries in a `context_tokens` window: a
/// twelfth of it at one byte per token, between [`MIN_USER_BYTES`] and the
/// whole budget. A prompt that succeeded whole can still be too large to
/// resend beside a summary in a small window, where instructions and tools
/// can take half of it: verbatim, it brings the request the compaction leaves
/// back over that window. The target's window is fixed, so
/// restart and later requests on it select identical bytes. Without one the
/// whole budget applies.
pub fn user_bytes(context_tokens: Option<u64>) -> usize {
    let whole = USER_TOKENS * 4;
    context_tokens.map_or(whole, |tokens| {
        usize::try_from(tokens / 12).map_or(whole, |bytes| bytes.clamp(MIN_USER_BYTES, whole))
    })
}

/// What the originals retained beside a summary carry in one target's
/// window, and how a shortened one names its durable original. Every bound
/// follows the target's fixed window, so restart and later requests on it
/// select identical bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetainedBudget {
    /// The most one retained input carries ([`user_bytes`]): its text bytes,
    /// or where `units` binds, its charge ([`charge`]).
    each: usize,
    /// The most all of them carry together, in [`USER_TOKENS`] units.
    total_tokens: usize,
    /// Below a 128K window, the most all of them charge together: an eighth
    /// of the window, in the units admission charges each message
    /// (framing included) with every JSON escape the body adds.
    units: Option<usize>,
    /// Whether the request offers `read_history`, which can page in a
    /// shortened original.
    history_tool: bool,
}

impl RetainedBudget {
    /// All retained originals together charge at most an eighth of a window
    /// below 128K, at one unit per byte, per-message framing and escapes
    /// included, the charge uncalibrated admission and the body make: four
    /// 4 KiB originals once took half a 32K window beside a summary,
    /// instructions and tools, and no trim could remove them; a thousand
    /// one-byte originals cost sixty-five times their text in framing, and
    /// four thousand NULs six times theirs in escapes. From a 128K window up,
    /// and without a known window, the [`USER_TOKENS`] budget applies as
    /// before, so large-window cache prefixes keep their bytes. One input
    /// never carries more than all of them may.
    /// Whether the request this budget serves offers `read_history`.
    pub fn history_tool(&self) -> bool {
        self.history_tool
    }

    /// The unit cap applied to retained user messages on small windows, if any.
    pub(crate) fn unit_cap(&self) -> Option<usize> {
        self.units
    }

    pub fn for_window(context_tokens: Option<u64>, history_tool: bool) -> Self {
        let units = context_tokens
            .and_then(|tokens| {
                let share = if tokens < 24_576 {
                    tokens / 16
                } else {
                    tokens / 8
                };
                usize::try_from(share).ok()
            })
            .filter(|units| *units < USER_TOKENS * 4);
        Self {
            each: user_bytes(context_tokens).min(units.unwrap_or(usize::MAX)),
            total_tokens: USER_TOKENS,
            units,
            history_tool,
        }
    }

    fn selection(self) -> SelectionBudget {
        SelectionBudget {
            each: self.each,
            total_tokens: self.total_tokens,
            units: self.units,
            history_tool: self.history_tool,
        }
    }
}

mod labels {
    pub const LEDGER_LABEL: &str = "[Harness-retained settled tool calls from durable history. Exact records, not model-written; omitted tool output is recoverable with the history tool.]\n";
    pub const SUMMARY_LABEL: &str = "[Model-written continuation summary. The current user input and retained exact history are authoritative. Omitted tool output is recoverable with the history tool.]\n";
}

#[cfg(feature = "testkit")]
pub use labels::LEDGER_LABEL;
#[cfg(all(test, not(feature = "testkit")))]
pub(crate) use labels::LEDGER_LABEL;
#[cfg(all(not(test), not(feature = "testkit")))]
use labels::LEDGER_LABEL;
pub use labels::SUMMARY_LABEL;

fn base_labelled_summary(summary: &str) -> String {
    format!("{SUMMARY_LABEL}{summary}")
}

/// Retention options for the prefix assembled before a compaction summary.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PrefixPolicy {
    pub(crate) original_users: bool,
    pub(crate) omit_tool_ledger: bool,
}

pub(crate) fn prefix_marked<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    host: &dyn ToolOutputFormatHost,
    (session, current): (&SessionId, &MessageId),
    (from_seq, until): (Option<EventSeq>, EventSeq),
    policy: PrefixPolicy,
    budget: RetainedBudget,
) -> Result<RetainedPrefix, RetainedUsersError> {
    if !policy.original_users {
        let mut items: Vec<CodexInputItem> =
            retained_facts::retained_facts(inbox, artifacts, host, session, current, until)?
                .into_iter()
                .map(user)
                .collect();
        if let Some(notice) = protected_minimum::consolidated_uncertainty_notice(
            inbox.store(),
            session,
            from_seq,
            until,
        )? {
            items.push(notice);
        }
        return Ok((items, std::collections::BTreeSet::new(), 0, None));
    }
    let selected = protected_minimum::select_retained_users(
        inbox,
        artifacts,
        host,
        (session, current),
        from_seq,
        until,
        budget.selection(),
    )?;
    let users = selected.items.len();
    let mut input = selected.items;
    let mut tool_ledger = None;
    if !policy.omit_tool_ledger {
        // A ledger contains text about completed calls, never replayed calls or
        // results. Exact tail exchanges retain their existing indivisible cut.
        let mut facts = String::new();
        retained_facts::tool_ledger(
            inbox.store(),
            artifacts,
            host,
            session,
            from_seq,
            until,
            &mut facts,
        )?;
        if !facts.is_empty() {
            tool_ledger = Some(input.len());
            input.push(user(format!("{LEDGER_LABEL}{facts}")));
        }
    }
    // Consolidate all pre-boundary unknown-effect warnings in `[from_seq..until)`
    // into at most one bounded uncertainty notice per compacted epoch.
    if let Some(notice) =
        protected_minimum::consolidated_uncertainty_notice(inbox.store(), session, from_seq, until)?
    {
        input.push(notice);
    }
    Ok((input, selected.shortened, users, tool_ledger))
}

/// A retained prefix, the indices of its shortened users, how many of its
/// leading items are durable user inputs, and the optional index of the
/// generated settled-tool ledger item. What follows the durable users — a tool
/// ledger, uncertainty notice, or facts digest — is generated: no durable
/// message stands for it.
pub(crate) type RetainedPrefix = (
    Vec<CodexInputItem>,
    std::collections::BTreeSet<usize>,
    usize,
    Option<usize>,
);

/// A request's history is planned, and shown to a context hook, before the
/// hook decides the tools it sends. Where the request as sent offers no
/// `read_history`, every shortened retained input in `items` that names it
/// names instead only that its original is stored, as a request planned
/// without the tool would; so does each failed input's notice among them,
/// the recovery reference at `references`, and each mail excerpt among the
/// history `mail`. The rest of each input is unchanged.
pub fn withdraw_history_tool(
    items: &mut [CodexInputItem],
    shortened: &std::collections::BTreeSet<usize>,
    mail: &std::collections::BTreeSet<usize>,
    references: &std::collections::BTreeSet<usize>,
) {
    for &index in references {
        if let Some(CodexInputItem::Message(message)) = items.get_mut(index) {
            if message.role == MessageRole::Assistant {
                if let Some(rewritten) =
                    super::recovery_reference::withdraw_history_tool(&message.content)
                {
                    message.content = rewritten;
                }
            }
        }
    }
    for &index in mail {
        if let Some(CodexInputItem::Message(message)) = items.get_mut(index) {
            if let Some(rewritten) =
                grapt_store::operation_mail::withdraw_read_history(&message.content)
            {
                message.content = rewritten;
            }
        }
    }
    for &index in shortened {
        let Some(item) = items.get_mut(index) else {
            continue;
        };
        match item {
            CodexInputItem::Message(message) if message.role == MessageRole::User => {
                if let Some(rewritten) = rewrite_offered_note(&message.content) {
                    message.content = rewritten;
                }
            }
            CodexInputItem::ImageUser { text, .. } => {
                if let Some(rewritten) = rewrite_offered_note(text.as_str())
                    .and_then(|next| grapt_provider::CodexToolText::try_new(next).ok())
                {
                    *text = rewritten;
                }
            }
            _ => {}
        }
    }
}

fn rewrite_offered_note(content: &str) -> Option<String> {
    if let Some(withdrawn) = user_input::withdraw_omission(content) {
        return Some(withdrawn);
    }
    let at = content.rfind(SHORTENED_NOTE)?;
    let note = offered_note(&content[at..])?;
    Some(format!("{}{note}", &content[..at]))
}

/// The note without `read_history` for `tail`, when `tail` is exactly the
/// note naming it.
fn offered_note(tail: &str) -> Option<String> {
    let rest = tail.strip_prefix(SHORTENED_NOTE)?;
    let (input, rest) = rest.split_once(" (")?;
    let (bytes, _) = rest.split_once(" bytes)")?;
    let bytes = bytes.parse().ok()?;
    (tail == shortened_note(input, bytes, true)).then(|| shortened_note(input, bytes, false))
}

fn user(content: String) -> CodexInputItem {
    CodexInputItem::Message(InputMessage {
        role: MessageRole::User,
        content,
    })
}

/// Request framing only: the stored summary and the next summarizer's anchor
/// remain exactly the model-written text. Legacy descriptors keep their label.
pub fn labelled_summary(summary: &str, original_users: bool) -> String {
    if original_users {
        base_labelled_summary(&format!(
            "[Earlier user messages are historical, not new requests. Later user corrections and the current input take precedence. Use the summary to track completion; do not repeat completed or cancelled work.]\n{summary}"
        ))
    } else {
        base_labelled_summary(summary)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RetainedUsersError {
    #[error("{0}")]
    ProtectedMinimum(#[from] ProtectedMinimumError),
    #[error("{0}")]
    UnreadableFacts(#[from] RetainedFactsError),
}

#[cfg(any(test, feature = "testkit"))]
impl From<RetainedUsersError> for String {
    fn from(error: RetainedUsersError) -> Self {
        error.to_string()
    }
}

#[cfg(feature = "testkit")]
pub fn prefix<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    host: &dyn ToolOutputFormatHost,
    ids: (&SessionId, &MessageId),
    until: EventSeq,
    original_users: bool,
    budget: RetainedBudget,
) -> Result<Vec<CodexInputItem>, RetainedUsersError> {
    prefix_marked(
        inbox,
        artifacts,
        host,
        ids,
        (None, until),
        PrefixPolicy {
            original_users,
            omit_tool_ledger: false,
        },
        budget,
    )
    .map(|(items, _, _, _)| items)
}

#[cfg(all(test, not(feature = "testkit")))]
pub(crate) fn prefix<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    host: &dyn ToolOutputFormatHost,
    ids: (&SessionId, &MessageId),
    until: EventSeq,
    original_users: bool,
    budget: RetainedBudget,
) -> Result<Vec<CodexInputItem>, RetainedUsersError> {
    prefix_marked(
        inbox,
        artifacts,
        host,
        ids,
        (None, until),
        PrefixPolicy {
            original_users,
            omit_tool_ledger: false,
        },
        budget,
    )
    .map(|(items, _, _, _)| items)
}

#[cfg(test)]
mod tests {
    use super::protected_minimum::bound_retained;
    use super::*;

    fn promoted(text: String) -> Result<grapt_session::inbox::PromotedMessage, String> {
        Ok(grapt_session::inbox::PromotedMessage {
            input: "msg_retained_large"
                .parse()
                .map_err(|error: grapt_types::IdError| error.to_string())?,
            kind: grapt_session::inbox::PromotedInputKind::User,
            text,
            description: None,
            metadata: None,
            seq: 1,
        })
    }

    /// The byte budget of a large or unknown window, as before units.
    fn bytes(each: usize, history_tool: bool) -> SelectionBudget {
        SelectionBudget {
            each,
            total_tokens: USER_TOKENS,
            units: None,
            history_tool,
        }
    }

    /// A prompt that succeeded whole keeps its opening, cut on a character
    /// boundary, and names its durable original once it passes its share of
    /// a small window; one at the share, or in a large window, stays exact.
    #[test]
    fn a_large_retained_input_keeps_its_opening_and_names_the_original() -> Result<(), String> {
        let small = user_bytes(Some(58_000));
        assert_eq!((small, user_bytes(None)), (4_833, 16_384));
        assert_eq!(user_bytes(Some(190_000)), 15_833);
        let text = format!("objective: ship it\n{}", "\u{e9}".repeat(8_000));
        let mut whole = promoted(text.clone())?;
        bound_retained(&mut whole, bytes(user_bytes(Some(300_000)), true));
        assert_eq!(whole.text, text);
        let mut exact = promoted("o".repeat(small))?;
        bound_retained(&mut exact, bytes(small, true));
        assert_eq!(exact.text.len(), small);
        let mut large = promoted(text)?;
        bound_retained(&mut large, bytes(small, true));
        assert!(large.text.len() <= small, "{}", large.text.len());
        assert!(large.text.starts_with("objective: ship it\n\u{e9}"));
        assert!(large
            .text
            .contains("msg_retained_large (16019 bytes) is shortened"));
        assert!(large
            .text
            .contains("read_history({\"message\":\"msg_retained_large\"})"));
        Ok(())
    }

    /// The note names only a tool the request offers: with `read_history` it
    /// says the original comes back in 8 KiB pages; without it, only that the
    /// original is stored, never a call the model cannot make.
    #[test]
    fn a_shortened_input_names_read_history_only_where_it_is_offered() -> Result<(), String> {
        let text = format!("objective: ship it\n{}", "x".repeat(20_000));
        let mut offered = promoted(text.clone())?;
        bound_retained(&mut offered, bytes(4_096, true));
        assert!(offered.text.len() <= 4_096);
        assert!(offered.text.contains(
            "read_history({\"message\":\"msg_retained_large\"}) returns it in 8 KiB pages"
        ));
        assert!(offered.text.contains("nextOffset"));
        let mut withheld = promoted(text)?;
        bound_retained(&mut withheld, bytes(4_096, false));
        assert!(withheld.text.len() <= 4_096);
        assert!(withheld.text.starts_with("objective: ship it\n"));
        assert!(!withheld.text.contains("read_history"), "{}", withheld.text);
        assert!(withheld
            .text
            .contains("(20019 bytes) is shortened to its opening here. Its full text stays in durable session history"));
        Ok(())
    }

    /// A context hook can remove `read_history` after the history naming it
    /// was planned. The request as sent then names only that each shortened
    /// original is stored, exactly as one planned without the tool would,
    /// keeps the same opening, and is never longer; so does a failed
    /// input's notice, and the recovery reference at its known position, not
    /// assistant prose that copies it. Other text is unchanged.
    #[test]
    fn a_withdrawn_history_tool_is_named_nowhere_in_the_history() -> Result<(), String> {
        let text = format!("objective: ship it\n{}", "x".repeat(20_000));
        let anchor = super::super::recovery_reference::RecoveryAnchor {
            message: None,
            event: None,
            older_cursor: None,
        };
        let reference = super::super::recovery_reference::item(
            &"ses_withdrawn".parse().map_err(|_| "session")?,
            &grapt_types::CompactionId::new("cmp_withdrawn").ok_or("compaction")?,
            (EventSeq::new(1), EventSeq::new(9)),
            &anchor,
            true,
        );
        let mut offered = promoted(text.clone())?;
        bound_retained(&mut offered, bytes(4_096, true));
        let mut withheld = promoted(text)?;
        bound_retained(&mut withheld, bytes(4_096, false));
        let quoted = format!(
            "the user wrote: read_history({{\"message\":\"x\"}}){}",
            shortened_note("msg_other", 9, false)
        );
        let mut items = vec![
            user(offered.text.clone()),
            user(quoted.clone()),
            CodexInputItem::Message(InputMessage {
                role: MessageRole::Assistant,
                content: offered.text.clone(),
            }),
            CodexInputItem::ImageUser {
                text: grapt_provider::CodexToolText::try_new(offered.text.clone())
                    .map_err(|error| error.to_string())?,
                images: grapt_provider::InputImages::try_new(vec![
                    grapt_provider::InputImage::try_new(
                        grapt_provider::ImageMedia::Png,
                        "AQID".to_owned(),
                        grapt_provider::ImageDetail::Original,
                        1,
                        1,
                    )
                    .map_err(|error| error.to_string())?,
                ])
                .map_err(|error| error.to_string())?,
            },
            // Verbatim current/historical user input that happens to end with the exact
            // tool-form note must never be rewritten because its index is not marked.
            user(offered.text.clone()),
            user(user_input::omission_notice(
                "msg_failed",
                9_000,
                false,
                true,
            )),
            reference.clone(),
            reference,
        ];
        let shortened = std::collections::BTreeSet::from([0usize, 3usize, 5usize]);
        let none = std::collections::BTreeSet::new();
        withdraw_history_tool(&mut items, &shortened, &none, &[6].into());
        let failed = user_input::omission_notice("msg_failed", 9_000, false, false);
        assert_eq!(items[5], user(failed));
        assert!(!format!("{:?}", items[6]).contains("read_history"));
        assert!(format!("{:?}", items[7]).contains("read_history"));
        let CodexInputItem::Message(rewritten) = &items[0] else {
            return Err("the retained input changed kind".into());
        };
        assert!(
            !rewritten.content.contains("read_history"),
            "{}",
            rewritten.content
        );
        assert!(rewritten.content.len() < offered.text.len());
        let note = shortened_note("msg_retained_large", 20_019, false);
        let opening = offered.text.find(SHORTENED_NOTE).ok_or("no note")?;
        assert_eq!(
            rewritten.content,
            format!("{}{note}", &offered.text[..opening])
        );
        assert!(withheld.text.ends_with(&note));
        // Only a user input's own note is rewritten.
        assert_eq!(items[1], user(quoted));
        assert!(
            matches!(&items[2], CodexInputItem::Message(message) if message.content == offered.text)
        );
        let CodexInputItem::ImageUser { text: img_text, .. } = &items[3] else {
            return Err("the image user input changed kind".into());
        };
        assert!(
            !img_text.as_str().contains("read_history"),
            "{}",
            img_text.as_str()
        );
        assert_eq!(img_text.as_str(), rewritten.content.as_str());
        assert_eq!(items[4], user(offered.text));
        Ok(())
    }

    /// A small window holds every retained original together to an eighth of
    /// itself in admission units, and one never past that; from 128K, and
    /// without a window, the whole budget stands in bytes, so large-window
    /// cache prefixes keep their bytes.
    #[test]
    fn the_collective_retained_budget_follows_the_window() {
        let small = RetainedBudget::for_window(Some(32_768), true);
        assert_eq!((small.each, small.units), (4_096, Some(4_096)));
        let medium = RetainedBudget::for_window(Some(65_536), true);
        assert_eq!((medium.each, medium.units), (5_461, Some(8_192)));
        for large in [Some(131_072), Some(190_000), None] {
            let budget = RetainedBudget::for_window(large, true);
            assert_eq!(budget.total_tokens, USER_TOKENS, "{large:?}");
            assert_eq!(budget.each, user_bytes(large), "{large:?}");
            assert_eq!(budget.units, None, "{large:?}");
        }
    }

    /// Where the window charges units, a message's share holds its framing
    /// and escapes: 4,096 NULs are 4,096 text bytes but 24,576 body bytes,
    /// so in a 32K window only an opening whose escaped bytes, note and
    /// framing come within the share is kept, and the note still names it.
    #[test]
    fn an_escaped_original_is_cut_by_what_the_window_charges() -> Result<(), String> {
        let budget = RetainedBudget::for_window(Some(32_768), true);
        let mut nul = promoted("\u{0}".repeat(4_096))?;
        bound_retained(&mut nul, budget.selection());
        let item = user(nul.text.clone());
        let charged = protected_minimum::charge(&item).ok_or("charge")?;
        assert!(charged <= budget.each, "{charged} units");
        assert_eq!(
            charged,
            protected_minimum::escaped(&nul.text) + 64,
            "the charge is its escaped body and framing"
        );
        assert!(nul.text.starts_with('\u{0}'));
        assert!(nul.text.contains("(4096 bytes) is shortened"));
        // A short plain message within its share is left exact.
        let mut plain = promoted("a".repeat(4_096 - 64))?;
        bound_retained(&mut plain, budget.selection());
        assert_eq!(plain.text, "a".repeat(4_096 - 64));
        Ok(())
    }
}
