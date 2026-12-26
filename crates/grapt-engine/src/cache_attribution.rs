//! Pure deterministic prompt-cache prefix-break attribution.
//!
//! Separates avoidable local prefix drift from required boundary resets and
//! unknown provider-side cache drops without touching network or storage.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use grapt_session::history::accounting::{AccountingAttempt, AccountingOperation};
use grapt_session::history::compaction_eval::CompactionBoundaryEval;
use grapt_types::request_cache::{
    ContextDiagnosticKind, PrefixBoundaryReason, PrefixBreakClass, RequestCacheComparison,
};
use serde::Serialize;

use crate::context_diagnostics::ContextDiagnostics;

/// Classify one request's prompt-cache continuity against its preceding coding
/// request from local prefix comparison, recorded boundary reason, and
/// provider-observed cache read tokens.
///
/// Only an explicitly recorded `Some(PrefixBoundaryReason::None)` classifies a
/// local prefix change as [`PrefixBreakClass::Avoidable`]. Absent provenance
/// (`None`, e.g. legacy v1 logs without a resolved durable boundary) stays
/// [`PrefixBreakClass::Unknown`].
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
        return match boundary_reason {
            Some(PrefixBoundaryReason::None) => PrefixBreakClass::Avoidable,
            Some(reason) => PrefixBreakClass::Required(reason),
            None => PrefixBreakClass::Unknown,
        };
    }
    if cmp.append_only || cmp.identical {
        if observed_cache_read_tokens == Some(0) && cmp.stable_input_items > 0 {
            return PrefixBreakClass::Unknown;
        }
        return PrefixBreakClass::Unchanged;
    }
    required_reason.map_or(PrefixBreakClass::Unknown, PrefixBreakClass::Required)
}

/// Resolve an attempt's boundary reason from its durable v2 fact when present,
/// or from durable session facts (committed compaction boundaries and model
/// switches) for legacy v1 rows lacking `boundaryReason`.
pub fn resolve_boundary_reason(
    attempt: &AccountingAttempt,
    attempts_by_id: &HashMap<&str, &AccountingAttempt>,
    boundaries: &[CompactionBoundaryEval],
) -> Option<PrefixBoundaryReason> {
    let request = attempt.request_cache.as_ref()?;
    if request.boundary_reason.is_some() {
        return request.boundary_reason;
    }
    let cmp = request.coding_comparison.as_ref()?;
    if cmp.changed_components.is_empty() {
        return None;
    }
    let prev_attempt = request
        .previous_coding_attempt
        .as_ref()
        .and_then(|id| attempts_by_id.get(id.as_str()).copied());
    let prev_seq = prev_attempt
        .and_then(|a| a.request_cache.as_ref().map(|r| r.seq))
        .or_else(|| prev_attempt.and_then(|a| a.opening.as_ref().map(|p| p.seq)));

    if let Some(prev_seq) = prev_seq {
        let crossed = boundaries
            .iter()
            .rfind(|b| b.seq > prev_seq && b.seq < request.seq);
        if let Some(boundary) = crossed {
            let compaction_only = cmp.changed_components.contains(&"input")
                && cmp
                    .changed_components
                    .iter()
                    .all(|c| matches!(*c, "input" | "instructions"));
            if compaction_only {
                return Some(match boundary.trigger.as_deref() {
                    Some("manual" | "user-requested") => PrefixBoundaryReason::ExplicitCompact,
                    _ => PrefixBoundaryReason::Compaction,
                });
            }
        }
    }

    if let (Some(prev_sel), Some(curr_sel)) = (
        prev_attempt.and_then(|a| a.selection.as_ref()),
        attempt.selection.as_ref(),
    ) {
        let model_changed =
            prev_sel.provider() != curr_sel.provider() || prev_sel.model() != curr_sel.model();
        if model_changed && cmp.changed_components.contains(&"target") {
            return Some(PrefixBoundaryReason::ModelOrRouteSwitch);
        }
    }

    None
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct PrefixBreakSummary {
    pub unchanged: u64,
    pub avoidable: u64,
    pub required: u64,
    pub unknown: u64,
    pub required_by_reason: BTreeMap<&'static str, u64>,
}

/// Batch callers supply reconciled attempts. A report that already classified
/// its rows can publish the same diagnostics without revisiting the history.
#[derive(Debug)]
pub enum PrefixBreakInput<'a> {
    Attempts(&'a [AccountingAttempt]),
    Classified(PrefixBreakSummary),
}

impl<'a, T: AsRef<[AccountingAttempt]> + ?Sized> From<&'a T> for PrefixBreakInput<'a> {
    fn from(attempts: &'a T) -> Self {
        Self::Attempts(attempts.as_ref())
    }
}

/// Count each coding attempt once and publish the closed-enum break counters.
pub fn summarize_prefix_breaks<'a>(
    input: impl Into<PrefixBreakInput<'a>>,
    boundaries: &[CompactionBoundaryEval],
    diagnostics: &ContextDiagnostics,
) -> PrefixBreakSummary {
    let summary = match input.into() {
        PrefixBreakInput::Attempts(attempts) => classify_attempts(attempts, boundaries),
        PrefixBreakInput::Classified(summary) => summary,
    };
    diagnostics.add(
        ContextDiagnosticKind::PrefixBreakAvoidable,
        summary.avoidable,
    );
    diagnostics.add(ContextDiagnosticKind::PrefixBreakRequired, summary.required);
    diagnostics.add(ContextDiagnosticKind::PrefixBreakUnknown, summary.unknown);
    summary
}

fn classify_attempts(
    attempts: &[AccountingAttempt],
    boundaries: &[CompactionBoundaryEval],
) -> PrefixBreakSummary {
    let attempts_by_id: HashMap<&str, &AccountingAttempt> =
        attempts.iter().map(|a| (a.attempt.as_str(), a)).collect();
    let mut summary = PrefixBreakSummary::default();
    let mut seen = BTreeSet::new();
    for attempt in attempts {
        if attempt.operation != AccountingOperation::Assistant {
            continue;
        }
        if !seen.insert(attempt.attempt.as_str()) {
            continue;
        }
        if let Some(class) = coding_break(attempt, &attempts_by_id, boundaries) {
            summary.record(class);
        }
    }
    summary
}

pub(crate) fn coding_break(
    attempt: &AccountingAttempt,
    attempts_by_id: &HashMap<&str, &AccountingAttempt>,
    boundaries: &[CompactionBoundaryEval],
) -> Option<PrefixBreakClass> {
    let request = attempt.request_cache.as_ref()?;
    let reason = resolve_boundary_reason(attempt, attempts_by_id, boundaries);
    if request.previous_coding_attempt.is_none()
        && !reason.is_some_and(PrefixBoundaryReason::is_required)
    {
        return None;
    }
    Some(classify_break(
        request.coding_comparison.as_ref(),
        reason,
        attempt
            .usage
            .cache_read()
            .map(|field| field.count().value()),
    ))
}

impl PrefixBreakSummary {
    pub(crate) fn record(&mut self, class: PrefixBreakClass) {
        match class {
            PrefixBreakClass::Unchanged => {
                self.unchanged = self.unchanged.saturating_add(1);
            }
            PrefixBreakClass::Avoidable => {
                self.avoidable = self.avoidable.saturating_add(1);
            }
            PrefixBreakClass::Required(reason) => {
                self.required = self.required.saturating_add(1);
                let count = self.required_by_reason.entry(reason.as_str()).or_insert(0);
                *count = count.saturating_add(1);
            }
            PrefixBreakClass::Unknown => {
                self.unknown = self.unknown.saturating_add(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_session::history::accounting::AccountingRequest;
    use grapt_session::history::compaction_eval::CompactionRecoveryWindow;
    use grapt_store::event::request_cache::RequestCacheFact;
    use grapt_store::event::session_message::AssistantSelection;
    use grapt_types::{AgentId, ModelId, PhysicalAttemptId, ProviderId, StepNumber};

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

    fn make_attempt(
        id: &str,
        seq: u64,
        prev: Option<&str>,
        comparison: Option<RequestCacheComparison>,
        boundary_reason: Option<PrefixBoundaryReason>,
        model: Option<(&str, &str)>,
    ) -> Result<AccountingAttempt, Box<dyn std::error::Error>> {
        let attempt = PhysicalAttemptId::new(id).ok_or("attempt")?;
        let step = StepNumber::new(1).ok_or("step")?;
        let selection = match model {
            Some((p, m)) => Some(AssistantSelection::new(
                AgentId::new("coding").ok_or("agent")?,
                ProviderId::new(p).ok_or("provider")?,
                ModelId::new(m).ok_or("model")?,
                None,
            )),
            None => None,
        };
        Ok(AccountingAttempt {
            attempt: attempt.clone(),
            request_cache: Some(AccountingRequest {
                fact: RequestCacheFact {
                    attempt,
                    step,
                    fingerprint: None,
                },
                boundary_reason,
                wire_bytes: None,
                stable_prefix_bytes: None,
                compiler_mode: None,
                seq,
                admitted_ms: (seq as i64) * 100,
                previous_attempt: None,
                comparison: None,
                previous_coding_attempt: prev.and_then(PhysicalAttemptId::new),
                coding_comparison: comparison,
            }),
            operation: AccountingOperation::Assistant,
            send_permitted: true,
            unbilled: false,
            terminal_observed: true,
            step: Some(step),
            selection,
            usage: grapt_types::usage::reconcile_usage(&[])?,
            opening: None,
            first_block: None,
            step_terminal: None,
            completed_at: None,
        })
    }

    fn dummy_window(window_calls: u32) -> CompactionRecoveryWindow {
        CompactionRecoveryWindow {
            window_calls,
            observed_calls: 0,
            fresh_input_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            output_tokens: None,
            cache_read_share: None,
            unchanged_reread_count: 0,
            repeated_search_count: 0,
            shell_tool_calls: 0,
            reread_scope: "direct-read-tools-raw-args-only",
            calls_to_next_substantive_action: None,
            wall_ms_to_next_substantive_action: None,
            calls_to_next_compaction: None,
            early_completion: Some(true),
            missing_usage_attempts: 0,
            missing_fingerprint_attempts: 0,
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
        assert_eq!(
            classify_break(Some(&append), None, Some(0)),
            PrefixBreakClass::Unknown
        );
        let drifted = cmp(vec!["tools"], 4, true, false, false);
        // Unattributed v1 drift (boundary_reason = None) -> Unknown, never Avoidable.
        assert_eq!(
            classify_break(Some(&drifted), None, Some(0)),
            PrefixBreakClass::Unknown
        );
        // Explicit v2 None boundary reason with drift -> Avoidable.
        assert_eq!(
            classify_break(Some(&drifted), Some(PrefixBoundaryReason::None), Some(0)),
            PrefixBreakClass::Avoidable
        );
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
        assert_eq!(classify_break(None, None, None), PrefixBreakClass::Unknown);
        assert_eq!(
            classify_break(None, Some(PrefixBoundaryReason::Compaction), None),
            PrefixBreakClass::Required(PrefixBoundaryReason::Compaction)
        );
        let capped = cmp(vec![], 512, false, false, false);
        assert_eq!(
            classify_break(Some(&capped), None, Some(100)),
            PrefixBreakClass::Unknown
        );
    }

    #[test]
    fn provenance_resolver_classifies_v1_compaction_model_switch_unknown_and_v2_avoidable(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let attempts = vec![
            make_attempt("a1", 1, None, None, None, Some(("openai", "gpt-5")))?,
            // v1 crossing compaction boundary at seq 5 -> Required(Compaction).
            make_attempt(
                "a2",
                10,
                Some("a1"),
                Some(cmp(vec!["input"], 0, true, false, false)),
                None,
                Some(("openai", "gpt-5")),
            )?,
            // v1 crossing model switch -> Required(ModelOrRouteSwitch).
            make_attempt(
                "a3",
                15,
                Some("a2"),
                Some(cmp(vec!["target"], 2, true, false, false)),
                None,
                Some(("anthropic", "claude-sonnet-4-5")),
            )?,
            // v1 unattributed tools drift -> Unknown.
            make_attempt(
                "a4",
                20,
                Some("a3"),
                Some(cmp(vec!["tools"], 2, true, false, false)),
                None,
                Some(("anthropic", "claude-sonnet-4-5")),
            )?,
            // v2 explicit None with drift -> Avoidable.
            make_attempt(
                "a5",
                25,
                Some("a4"),
                Some(cmp(vec!["tools"], 2, true, false, false)),
                Some(PrefixBoundaryReason::None),
                Some(("anthropic", "claude-sonnet-4-5")),
            )?,
        ];
        let boundaries = vec![CompactionBoundaryEval {
            seq: 5,
            committed_ms: 500,
            compaction_id: None,
            trigger: Some("auto".to_owned()),
            window_5: dummy_window(5),
            window_10: dummy_window(10),
        }];
        let diag = ContextDiagnostics::default();
        let summary = summarize_prefix_breaks(&attempts, &boundaries, &diag);
        assert_eq!(summary.required, 2);
        assert_eq!(summary.required_by_reason.get("compaction"), Some(&1));
        assert_eq!(
            summary.required_by_reason.get("model-or-route-switch"),
            Some(&1)
        );
        assert_eq!(summary.unknown, 1);
        assert_eq!(summary.avoidable, 1);

        // Report order can put a predecessor after its dependent. A repeated
        // ID still gets a row, but only its first coding break is counted.
        let mut attempts = attempts;
        attempts.reverse();
        attempts.push(make_attempt("a2", 26, Some("a1"), None, None, None)?);
        // The last a2 lacks a selection, so a3 can no longer prove a model switch.
        let expected =
            summarize_prefix_breaks(&attempts, &boundaries, &ContextDiagnostics::default());
        assert_eq!((expected.required, expected.unknown), (1, 2));
        let snapshot = grapt_session::history::accounting::AccountingSnapshot {
            session: "ses_breaks".parse()?,
            last_seq: Some(26),
            events_read: 6,
            bytes_read: 100,
            enumeration_complete: true,
            operational_coverage_complete: true,
            attempts,
        };
        let eval = grapt_session::history::compaction_eval::CompactionEvalSnapshot {
            boundaries,
            lifecycle: Default::default(),
            rows_read: 1,
            bytes_read: 10,
            complete: true,
        };
        let report = serde_json::to_value(crate::usage_accounting::report(
            snapshot,
            Some(&eval),
            None,
        )?)?;
        assert_eq!(
            report["compaction_recovery"]["prefix_breaks"],
            serde_json::to_value(expected)?
        );
        assert_eq!(
            report["compaction_recovery"]["reconciled_attempts"]["coding"],
            5
        );
        assert_eq!(
            report["attempts"][3]["request_cache"]["prefix_break"]["reason"],
            "compaction"
        );
        assert_eq!(
            report["attempts"][5]["request_cache"]["prefix_break"]["class"],
            "unknown"
        );
        Ok(())
    }
}
