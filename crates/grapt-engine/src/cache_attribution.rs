//! Pure deterministic prompt-cache prefix-break attribution.
//!
//! Separates avoidable local prefix drift from required boundary resets and
//! unknown provider-side cache drops without touching network or storage.

use std::collections::{BTreeMap, BTreeSet};

use grapt_session::history::accounting::{AccountingAttempt, AccountingOperation};
use grapt_types::request_cache::{
    ContextDiagnosticKind, PrefixBoundaryReason, PrefixBreakClass, RequestCacheComparison,
};
use serde::Serialize;

use crate::context_diagnostics::ContextDiagnostics;

/// Classify one request's prompt-cache continuity against its preceding coding
/// request from local prefix comparison, recorded boundary reason, and
/// provider-observed cache read tokens.
pub fn classify_break(
    comparison: Option<&RequestCacheComparison>,
    boundary_reason: Option<PrefixBoundaryReason>,
    observed_cache_read_tokens: Option<u64>,
) -> PrefixBreakClass {
    let required_reason = boundary_reason.filter(|reason| reason.is_required());
    let Some(cmp) = comparison else {
        return required_reason.map_or(PrefixBreakClass::Unknown, PrefixBreakClass::Required);
    };
    if !cmp.changed_components.is_empty() {
        return required_reason.map_or(PrefixBreakClass::Avoidable, PrefixBreakClass::Required);
    }
    if cmp.append_only || cmp.identical {
        if observed_cache_read_tokens == Some(0) && cmp.stable_input_items > 0 {
            return PrefixBreakClass::Unknown;
        }
        return PrefixBreakClass::Unchanged;
    }
    required_reason.map_or(PrefixBreakClass::Unknown, PrefixBreakClass::Required)
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct PrefixBreakSummary {
    pub unchanged: u64,
    pub avoidable: u64,
    pub required: u64,
    pub unknown: u64,
    pub required_by_reason: BTreeMap<&'static str, u64>,
}

/// Summarize coding-to-coding prefix breaks across reconciled attempts,
/// counting each `PhysicalAttemptId` at most once and feeding closed-enum
/// break counters into `diagnostics`.
pub fn summarize_prefix_breaks(
    attempts: &[AccountingAttempt],
    diagnostics: &ContextDiagnostics,
) -> PrefixBreakSummary {
    let mut summary = PrefixBreakSummary::default();
    let mut seen = BTreeSet::new();
    for attempt in attempts {
        if attempt.operation != AccountingOperation::Assistant {
            continue;
        }
        if !seen.insert(attempt.attempt.as_str()) {
            continue;
        }
        let Some(request) = attempt.request_cache.as_ref() else {
            continue;
        };
        if request.previous_coding_attempt.is_none()
            && !request
                .boundary_reason
                .is_some_and(PrefixBoundaryReason::is_required)
        {
            continue;
        }
        let observed_cache_read = attempt.usage.cache_read().map(|f| f.count().value());
        let class = classify_break(
            request.coding_comparison.as_ref(),
            request.boundary_reason,
            observed_cache_read,
        );
        match class {
            PrefixBreakClass::Unchanged => {
                summary.unchanged = summary.unchanged.saturating_add(1);
            }
            PrefixBreakClass::Avoidable => {
                summary.avoidable = summary.avoidable.saturating_add(1);
                diagnostics.record(ContextDiagnosticKind::PrefixBreakAvoidable);
            }
            PrefixBreakClass::Required(reason) => {
                summary.required = summary.required.saturating_add(1);
                let count = summary
                    .required_by_reason
                    .entry(reason.as_str())
                    .or_insert(0);
                *count = count.saturating_add(1);
                diagnostics.record(ContextDiagnosticKind::PrefixBreakRequired);
            }
            PrefixBreakClass::Unknown => {
                summary.unknown = summary.unknown.saturating_add(1);
                diagnostics.record(ContextDiagnosticKind::PrefixBreakUnknown);
            }
        }
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmp(
        changed: Vec<&'static str>,
        stable: usize,
        complete: bool,
        append_only: bool,
        identical: bool,
    ) -> RequestCacheComparison {
        RequestCacheComparison {
            changed_components: changed,
            stable_input_items: stable,
            stable_input_hash: None,
            complete,
            append_only,
            identical,
        }
    }

    #[test]
    fn classify_break_separates_unchanged_avoidable_required_and_unknown() {
        let append = cmp(vec![], 4, true, true, false);
        assert_eq!(
            classify_break(Some(&append), None, Some(4096)),
            PrefixBreakClass::Unchanged
        );
        assert_eq!(
            classify_break(Some(&append), Some(PrefixBoundaryReason::None), None),
            PrefixBreakClass::Unchanged
        );
        // Unchanged eligible local prefix with zero observed cache read -> Unknown.
        assert_eq!(
            classify_break(Some(&append), None, Some(0)),
            PrefixBreakClass::Unknown
        );
        // Changed local prefix with no reason -> Avoidable.
        let drifted = cmp(vec!["tools"], 4, true, false, false);
        assert_eq!(
            classify_break(Some(&drifted), None, Some(0)),
            PrefixBreakClass::Avoidable
        );
        assert_eq!(
            classify_break(Some(&drifted), Some(PrefixBoundaryReason::None), Some(0)),
            PrefixBreakClass::Avoidable
        );
        // Changed local prefix with recorded boundary reason -> Required(reason).
        for reason in [
            PrefixBoundaryReason::Compaction,
            PrefixBoundaryReason::ExplicitCompact,
            PrefixBoundaryReason::InstructionRefresh,
            PrefixBoundaryReason::PolicyChange,
            PrefixBoundaryReason::ModelOrRouteSwitch,
            PrefixBoundaryReason::ToolLensSwitch,
            PrefixBoundaryReason::McpCatalogChange,
            PrefixBoundaryReason::RetryFallback,
        ] {
            assert_eq!(
                classify_break(Some(&drifted), Some(reason), Some(0)),
                PrefixBreakClass::Required(reason)
            );
        }
        // Missing comparison without reason -> Unknown.
        assert_eq!(classify_break(None, None, None), PrefixBreakClass::Unknown);
        assert_eq!(
            classify_break(None, Some(PrefixBoundaryReason::Compaction), None),
            PrefixBreakClass::Required(PrefixBoundaryReason::Compaction)
        );
        // Capped indeterminate comparison without reason -> Unknown.
        let capped = cmp(vec![], 512, false, false, false);
        assert_eq!(
            classify_break(Some(&capped), None, Some(100)),
            PrefixBreakClass::Unknown
        );
    }
}
