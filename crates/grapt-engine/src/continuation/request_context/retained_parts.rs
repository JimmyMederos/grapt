//! Restore a retained compaction's boundary facts, evidence and summary.

use grapt_provider::CodexInputItem;
use grapt_session::inbox::{ExposedStore, Inbox};
use grapt_types::{EventSeq, RequestContextIdentity};

use super::RequestContextConfig;
use crate::continuation::context_error::{self, ContextError};
use crate::continuation::rows::ContextBytes;
use crate::continuation::tool_outputs::ToolOutputFormatHost;
use crate::continuation::{recovery_reference, retained, retained_users};

/// What a retained compaction contributes before the conversation.
pub(super) struct RetainedParts {
    pub(super) prefix: Vec<CodexInputItem>,
    pub(super) shortened: std::collections::BTreeSet<usize>,
    /// How many leading items of `prefix` are durable user inputs.
    pub(super) users: usize,
    /// Recovery reference and optional verified evidence indices in `prefix`.
    pub(super) reference: Option<usize>,
    pub(super) verified_evidence: Option<usize>,
    pub(super) summary: Option<String>,
    pub(super) provider: Vec<CodexInputItem>,
    pub(super) original_users: bool,
    pub(super) identity: Option<RequestContextIdentity>,
    pub(super) consolidated_unknown_before: Option<u64>,
}

/// The retained prefix, recovery reference and summary, checked to fit
/// beside a conversation of `bytes` and `items`.
pub(super) fn retained_parts<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
    inbox: &Inbox<S>,
    retained: Option<&retained::RetainedContext>,
    preserved_until: Option<EventSeq>,
    bytes: ContextBytes,
    items: usize,
) -> Result<RetainedParts, ContextError> {
    let (mut prefix, shortened, users, _) = match retained {
        Some(retained) => retained_users::prefix_marked(
            inbox,
            config.artifacts,
            host,
            (config.session, &retained.input),
            (
                preserved_until.filter(|_| config.summary_floor.is_none()),
                retained.from,
            ),
            retained_users::PrefixPolicy {
                original_users: retained.original_users,
                omit_tool_ledger: retained.omit_tool_ledger,
            },
            config.retained_users,
        )?,
        None => (Vec::new(), std::collections::BTreeSet::new(), 0, None),
    };
    let (mut reference, mut verified_evidence) = (None, None);
    if let Some(retained) = retained {
        reference = Some(prefix.len());
        let anchor = recovery_reference::anchor(inbox, config.session, retained.from)?;
        prefix.push(recovery_reference::item(
            config.session,
            &retained.compaction,
            (retained.from, retained.source_head),
            &anchor,
            config.retained_users.history_tool(),
        ));
        if let Some(evidence) = &retained.verified_evidence {
            verified_evidence = Some(prefix.len());
            prefix.push(evidence.as_input_item());
        }
    }
    let original_users = retained.is_some_and(|retained| retained.original_users);
    let (summary, provider) = match retained.map(|retained| &retained.summary) {
        Some(retained::RetainedSummary::Text(text)) => (Some(text.clone()), Vec::new()),
        Some(retained::RetainedSummary::Provider(items)) => (
            None,
            items
                .iter()
                .cloned()
                .map(CodexInputItem::ProviderReplay)
                .collect(),
        ),
        None => (None, Vec::new()),
    };
    let boundary_start = usize::from(
        crate::continuation::prefix_preservation::boundary_needs_response_start(
            preserved_until.is_some(),
            &prefix,
            summary.is_some(),
        ),
    );
    if summary.is_some() || !provider.is_empty() {
        context_error::retained_fit(
            bytes,
            items + boundary_start,
            &prefix,
            summary.as_deref(),
            &provider,
            original_users,
        )?;
    }
    Ok(RetainedParts {
        prefix,
        shortened,
        users,
        reference,
        verified_evidence,
        summary,
        provider,
        original_users,
        identity: retained.map(|retained| retained.identity.clone()),
        consolidated_unknown_before: retained.map(|retained| retained.from.value()),
    })
}
