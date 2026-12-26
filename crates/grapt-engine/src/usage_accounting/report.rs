use std::collections::{HashMap, HashSet};

use super::pricing::PricePolicy;
use crate::cache_accounting::CostTruth;
use crate::cache_attribution::{
    coding_break, summarize_prefix_breaks, PrefixBreakInput, PrefixBreakSummary,
};
use crate::context_diagnostics::ContextDiagnostics;
use grapt_session::history::accounting::{
    AccountingAttempt, AccountingOperation, AccountingSnapshot,
};
use grapt_session::history::compaction_eval::{CompactionBoundaryEval, CompactionEvalSnapshot};
use grapt_types::request_cache::{
    ContextCompilerMode, ContextDiagnosticKind, PrefixBoundaryReason,
};
use grapt_types::tool_lens::ModelToolFamily;
use grapt_types::StepNumber;
use serde::Serialize;
use serde_json::{json, Value};

/// Why durable facts could not be reported as observed.
#[derive(Debug, thiserror::Error)]
pub enum ReportError {
    #[error("{0}")]
    Price(#[from] super::pricing::PriceError),
    #[error("derived report cannot claim billed cost")]
    BilledClaim,
    #[error("durable latency endpoint {end} precedes its start {start}")]
    LatencyBackwards { start: i64, end: i64 },
    #[error("latency arithmetic overflow")]
    LatencyOverflow,
    #[error("{0}")]
    TokenSum(#[source] grapt_types::TokenCountError),
}

#[derive(Debug, Serialize)]
pub struct AccountingReport {
    schema: &'static str,
    session: String,
    snapshot_last_seq: Option<u64>,
    enumeration_complete: bool,
    incompleteness_reason: Option<&'static str>,
    coverage: &'static str,
    session_totals: Value,
    observed_subtotals: Value,
    price_policy: Value,
    attempts: Vec<Value>,
    compaction_recovery: Value,
}

pub fn report(
    snapshot: AccountingSnapshot,
    compaction_eval: Option<&CompactionEvalSnapshot>,
    policy: Option<(&PricePolicy, &str)>,
) -> Result<AccountingReport, ReportError> {
    let mut totals = super::totals::Totals::default();
    let mut recovery = Recovery::default();
    let mut attempts_by_id = HashMap::with_capacity(snapshot.attempts.len());
    let mut coding_ids = HashSet::new();
    let mut legacy = Vec::new();
    let eval_boundaries = compaction_eval.map_or(&[][..], |e| &e.boundaries[..]);
    let mut attempts = Vec::with_capacity(snapshot.attempts.len());
    for attempt in &snapshot.attempts {
        let id = attempt.attempt.as_str();
        let first = attempts_by_id.insert(id, attempt).is_none();
        recovery.observe(attempt, first);
        let mut prefix_break = None;
        if attempt.operation == AccountingOperation::Assistant {
            let first_coding = coding_ids.insert(id);
            // Only changed legacy comparisons need a previous attempt. IDs
            // aren't chronological, and duplicate IDs resolve to the last row.
            if attempt.request_cache.as_ref().is_some_and(|req| {
                req.boundary_reason.is_none()
                    && req.previous_coding_attempt.is_some()
                    && req
                        .coding_comparison
                        .as_ref()
                        .is_some_and(|cmp| !cmp.changed_components.is_empty())
            }) {
                legacy.push((attempts.len(), attempt, first_coding));
            } else {
                prefix_break =
                    recovery.prefix_break(attempt, first_coding, &attempts_by_id, eval_boundaries);
            }
        }
        attempts.push(attempt_json(
            attempt,
            policy,
            prefix_break,
            totals.observe(attempt),
        )?);
    }
    let (session_totals, observed_subtotals) =
        totals.finish(&snapshot).map_err(ReportError::TokenSum)?;
    for (index, attempt, first_coding) in legacy {
        attempts[index]["request_cache"]["prefix_break"] = recovery
            .prefix_break(attempt, first_coding, &attempts_by_id, eval_boundaries)
            .unwrap_or_default();
    }
    let compaction_recovery = recovery.finish(attempts_by_id.len(), compaction_eval);
    Ok(AccountingReport {
        schema: "secode.session-accounting.v1",
        session: snapshot.session.as_str().to_owned(),
        snapshot_last_seq: snapshot.last_seq,
        enumeration_complete: snapshot.enumeration_complete,
        incompleteness_reason: if snapshot.enumeration_complete {
            None
        } else {
            Some("event-page-bound")
        },
        price_policy: policy.map_or(
            Value::Null,
            |(p, digest)| json!({"version":p.version(),"sha256":digest}),
        ),
        attempts,
        compaction_recovery,
        coverage: "send-permit-ledger-and-session-events",
        session_totals,
        observed_subtotals,
    })
}

fn attempt_json(
    attempt: &AccountingAttempt,
    policy: Option<(&PricePolicy, &str)>,
    prefix_break: Option<Value>,
    usage_outcome: Value,
) -> Result<Value, ReportError> {
    let usage = &attempt.usage;
    let opened_ms = attempt.opening.as_ref().map(|p| p.created_ms);
    let first_output_ms = attempt.first_block.as_ref().map(|p| p.created_ms);
    let field = |value: Option<&grapt_types::usage::ReconciledUsageField>| -> Value {
        value.map_or_else(|| json!({"status":"unavailable","reason":"not-observed"}), |value| {
                    json!({"status":"observed","tokens":value.count().value(),
                        "provenance":provenance(value.provenance()),"phase":match value.phase() { grapt_types::UsageObservationPhase::DuringStream=>"during-stream", grapt_types::UsageObservationPhase::Terminal=>"terminal", grapt_types::UsageObservationPhase::Reconciled=>"reconciled" }})
                })
    };
    let (cost, reason) = match (policy, &attempt.selection) {
        (Some((policy, _)), Some(selection)) => policy.estimate(
            selection.provider().as_str(),
            selection.model().as_str(),
            usage,
        )?,
        (None, _) => (CostTruth::Unavailable, Some("price-policy-unavailable")),
        (_, None) => (
            CostTruth::Unavailable,
            Some("exact-attempt-model-unavailable"),
        ),
    };
    let cost = match cost {
        CostTruth::Estimated { amount, policy } => {
            json!({"status":"estimated","usd":amount.amount(),"policy":policy.as_str(),"scope":"observed-usage-only",
                    "terminal_usage":attempt.terminal_observed && super::pricing::final_usage(usage)})
        }
        CostTruth::Unavailable => json!({"status":"unavailable","reason":reason}),
        CostTruth::Billed(_) => return Err(ReportError::BilledClaim),
    };
    let latency = elapsed(opened_ms, first_output_ms)?;
    let completion = attempt.completed_at.map(|at| at.as_millis());
    let completion_latency = elapsed(opened_ms, completion)?;
    Ok(
        json!({"attempt":attempt.attempt.as_str(),"step":attempt.step.map(StepNumber::value),
                "terminal_request_observed":attempt.terminal_observed,
                "request_cache":attempt.request_cache.as_ref().map(|req| request_cache(req, prefix_break)),
                "operation":match attempt.operation { AccountingOperation::Assistant=>"assistant",AccountingOperation::Compaction=>"compaction",AccountingOperation::CacheRefresh{..}=>"cache-refresh",AccountingOperation::Unknown=>"unavailable" },
                "dispatch_status":if attempt.send_permitted {"send-permitted"} else {"unavailable"},
                "usage_outcome":usage_outcome,
                "identity_status":if attempt.step.is_some() {"joined"} else {"step-unavailable"},
                "step_terminal_observed":attempt.step_terminal.is_some(),
                "provider":attempt.selection.as_ref().map(|s| s.provider().as_str()),
                "model":attempt.selection.as_ref().map(|s| s.model().as_str()),
                "usage":{"input_total":field(usage.input_total()),"input_fresh":field(usage.input_fresh()),
                    "legacy_input_ambiguous":field(usage.legacy_input()),"output":field(usage.output()),
                    "reasoning":field(usage.reasoning()),"cache_read":field(usage.cache_read()),
                    "cache_write":field(usage.cache_write()),"total":field(usage.total())},
                "cost":cost,"latency":{"basis":"durable-assistant-opening-to-first-block-not-network-first-token",
                    "opened_ms":opened_ms,"first_block_ms":first_output_ms,
                    "opening_event":attempt.opening.as_ref().map(|p|p.event.as_str()),
                    "first_block_event":attempt.first_block.as_ref().map(|p|p.event.as_str()),
                    "first_block_elapsed_ms":latency,"step_completed_ms":completion,
                    "step_completion_elapsed_ms":completion_latency,
                    "missing_endpoint_reason":if latency.is_none() {Some("durable-endpoint-unavailable")} else {None}}}),
    )
}

#[derive(Default)]
struct Recovery {
    coding: u64,
    compaction: u64,
    cache_refresh: u64,
    unknown: u64,
    family: Option<ModelToolFamily>,
    mode: Option<(bool, u64, ContextCompilerMode)>,
    prefix_breaks: PrefixBreakSummary,
}

impl Recovery {
    fn observe(&mut self, attempt: &AccountingAttempt, first: bool) {
        // Prefer assistant provenance, then the greatest durable sequence.
        // Equal sequences retain the last observation, including duplicates.
        if let Some(req) = &attempt.request_cache {
            if let Some(mode) = req.compiler_mode {
                let coding = attempt.operation == AccountingOperation::Assistant;
                if self
                    .mode
                    .is_none_or(|(prior, seq, _)| (coding, req.seq) >= (prior, seq))
                {
                    self.mode = Some((coding, req.seq, mode));
                }
            }
        }
        if !first {
            return;
        }
        match attempt.operation {
            AccountingOperation::Assistant => {
                self.coding = self.coding.saturating_add(1);
                if self.family.is_none() || self.family == Some(ModelToolFamily::Unknown) {
                    if let Some(sel) = attempt.selection.as_ref() {
                        self.family = Some(crate::tool_lens::classify_model_family(
                            sel.provider().as_str(),
                            sel.model().as_str(),
                            None,
                        ));
                    }
                }
            }
            AccountingOperation::Compaction => self.compaction = self.compaction.saturating_add(1),
            AccountingOperation::CacheRefresh { .. } => {
                self.cache_refresh = self.cache_refresh.saturating_add(1);
            }
            AccountingOperation::Unknown => self.unknown = self.unknown.saturating_add(1),
        }
    }

    fn prefix_break(
        &mut self,
        attempt: &AccountingAttempt,
        first_coding: bool,
        attempts_by_id: &HashMap<&str, &AccountingAttempt>,
        boundaries: &[CompactionBoundaryEval],
    ) -> Option<Value> {
        let class = coding_break(attempt, attempts_by_id, boundaries)?;
        if first_coding {
            self.prefix_breaks.record(class);
        }
        Some(json!({
            "class": class.as_str(),
            "reason": class.boundary_reason().map(|reason| reason.as_str()),
        }))
    }

    fn finish(self, unique: usize, compaction_eval: Option<&CompactionEvalSnapshot>) -> Value {
        let diagnostics = ContextDiagnostics::default();
        let prefix_breaks = summarize_prefix_breaks(
            PrefixBreakInput::Classified(self.prefix_breaks),
            &[],
            &diagnostics,
        );
        let (complete, boundaries, lifecycle) = if let Some(eval) = compaction_eval {
            diagnostics.add(
                ContextDiagnosticKind::CompactionStarted,
                eval.lifecycle.started,
            );
            diagnostics.add(
                ContextDiagnosticKind::CompactionSucceeded,
                eval.lifecycle.succeeded,
            );
            diagnostics.add(
                ContextDiagnosticKind::CompactionFallbackUsed,
                eval.lifecycle.fallback_used,
            );
            if let Some(unfittable) = eval.lifecycle.unfittable {
                diagnostics.add(ContextDiagnosticKind::CompactionUnfittable, unfittable);
            }
            for boundary in &eval.boundaries {
                diagnostics.add(
                    ContextDiagnosticKind::PostCompactionUnchangedReread,
                    u64::from(boundary.window_10.unchanged_reread_count),
                );
                diagnostics.add(
                    ContextDiagnosticKind::PostCompactionRepeatedSearch,
                    u64::from(boundary.window_10.repeated_search_count),
                );
            }
            (eval.complete, json!(eval.boundaries), json!(eval.lifecycle))
        } else {
            (false, json!([]), Value::Null)
        };
        let exported_diagnostics = diagnostics.export(
            self.mode.map(|(_, _, mode)| mode),
            self.family.unwrap_or(ModelToolFamily::Unknown),
        );
        json!({
            "complete": complete,
            "reconciled_attempts": {
                "total_unique": unique,
                "coding": self.coding,
                "compaction": self.compaction,
                "cache_refresh": self.cache_refresh,
                "unknown": self.unknown,
            },
            "lifecycle": lifecycle,
            "prefix_breaks": prefix_breaks,
            "boundaries": boundaries,
            "diagnostics": exported_diagnostics,
        })
    }
}

fn comparison_json(c: &grapt_types::request_cache::RequestCacheComparison) -> Value {
    json!({
        "changed_components": c.changed_components,
        "stable_input_items": c.stable_input_items,
        "stable_input_hash": c.stable_input_hash.as_ref().map(grapt_store::event::request_cache::hash_hex),
        "complete": c.complete,
        "append_only": c.append_only,
        "identical": c.identical,
    })
}

fn request_cache(
    request: &grapt_session::history::accounting::AccountingRequest,
    prefix_break: Option<Value>,
) -> Value {
    // Keep the per-item ladder in durable events; exports need only its comparison boundary.
    let mut record = if request.boundary_reason.is_some()
        || request.wire_bytes.is_some()
        || request.stable_prefix_bytes.is_some()
        || request.compiler_mode.is_some()
    {
        grapt_store::event::request_cache::encode_v2(
            &grapt_store::event::request_cache::RequestCacheFactV2 {
                fact: request.fact.clone(),
                boundary_reason: request.boundary_reason,
                wire_bytes: request.wire_bytes,
                stable_prefix_bytes: request.stable_prefix_bytes,
                compiler_mode: request.compiler_mode,
            },
        )
    } else {
        grapt_store::event::request_cache::encode(&request.fact)
    };
    if let Some(fp) = record.get_mut("fingerprint").and_then(Value::as_object_mut) {
        fp.remove("prefixes");
    }
    let comparison = request.comparison.as_ref().map(comparison_json);
    let coding_comparison = request.coding_comparison.as_ref().map(comparison_json);
    json!({
        "admitted_ms": request.admitted_ms,
        "previous_attempt": request.previous_attempt.as_ref().map(|a| a.as_str()),
        "previous_coding_attempt": request.previous_coding_attempt.as_ref().map(|a| a.as_str()),
        "boundary_reason": request.boundary_reason.map(PrefixBoundaryReason::as_str),
        "wire_bytes": request.wire_bytes,
        "stable_prefix_bytes": request.stable_prefix_bytes,
        "record": record,
        "comparison": comparison,
        "coding_comparison": coding_comparison,
        "prefix_break": prefix_break,
    })
}

fn provenance(value: &grapt_types::UsageProvenance) -> Value {
    use grapt_types::{UsageDerivation, UsageProvenance};
    match value {
        UsageProvenance::ProviderReported => json!({"kind":"provider-reported"}),
        UsageProvenance::ProviderDerived { rule } => {
            json!({"kind":"provider-derived","rule":match rule {
            UsageDerivation::InputFromPromptAndToolUse=>"input-from-prompt-and-tool-use",
            UsageDerivation::OutputFromTotalLessInput=>"output-from-total-less-input",
            UsageDerivation::FreshFromInclusiveInput=>"fresh-from-inclusive-input",
            UsageDerivation::InclusiveInputFromPartition=>"inclusive-input-from-partition"}})
        }
        UsageProvenance::HarnessEstimated { policy } => {
            json!({"kind":"harness-estimated","policy":policy.as_str()})
        }
    }
}

/// One interval between two durable endpoints, or `None` when either is absent.
///
/// These endpoints are neither dispatch nor first output, so `LatencySample`'s
/// prompt-phase boundaries would mislabel them. Its rules are kept: a backwards
/// pair is refused rather than clamped, and so is arithmetic overflow.
fn elapsed(start: Option<i64>, end: Option<i64>) -> Result<Option<i64>, ReportError> {
    let (Some(start), Some(end)) = (start, end) else {
        return Ok(None);
    };
    if end < start {
        return Err(ReportError::LatencyBackwards { start, end });
    }
    end.checked_sub(start)
        .map(Some)
        .ok_or(ReportError::LatencyOverflow)
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_session::history::accounting::AccountingAttempt;
    use grapt_types::{
        AttemptUsage, PhysicalAttemptId, TokenCount, UsageField, UsageObservationPhase,
    };

    #[test]
    fn lua_report_keeps_absent_fields_and_missing_timing_absent(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let observation = AttemptUsage::observed(
            UsageField::ABSENT,
            UsageField::ABSENT,
            UsageField::reported(TokenCount::new(0).map_err(|e| e.to_string())?),
            UsageField::ABSENT,
            UsageField::ABSENT,
            UsageField::ABSENT,
            UsageField::ABSENT,
            UsageObservationPhase::DuringStream,
        );
        let usage =
            grapt_types::usage::reconcile_usage(&[observation]).map_err(|e| e.to_string())?;
        let snapshot = AccountingSnapshot {
            session: "ses_report".parse().map_err(|_| "session")?,
            last_seq: Some(4),
            events_read: 1,
            bytes_read: 100,
            enumeration_complete: true,
            operational_coverage_complete: false,
            attempts: vec![AccountingAttempt {
                request_cache: None,
                terminal_observed: false,
                operation: AccountingOperation::Assistant,
                send_permitted: false,
                unbilled: false,
                attempt: PhysicalAttemptId::new("pat_report").ok_or("attempt")?,
                step: None,
                selection: None,
                usage,
                opening: None,
                first_block: None,
                step_terminal: None,
                completed_at: None,
            }],
        };
        let result =
            serde_json::to_value(report(snapshot, None, None)?).map_err(|e| e.to_string())?;
        assert_eq!(
            result["attempts"][0]["usage"]["input_fresh"]["status"], "unavailable",
            "absence became zero"
        );
        assert_eq!(result["attempts"][0]["usage"]["output"]["tokens"], 0);
        assert_eq!(result["attempts"][0]["operation"], "assistant");
        assert!(result["attempts"][0]["latency"]["first_block_elapsed_ms"].is_null());
        assert_eq!(
            elapsed(Some(0), None)?,
            None,
            "missing timestamp resurrected"
        );
        assert_eq!(elapsed(Some(0), Some(0))?, Some(0));
        assert!(elapsed(Some(2), Some(1)).is_err());
        assert!(elapsed(Some(i64::MIN), Some(i64::MAX)).is_err());
        Ok(())
    }

    #[test]
    fn summary_usage_is_visible_without_inventing_model_cost_or_total_coverage(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let field = |count| {
            TokenCount::new(count)
                .map(UsageField::reported)
                .map_err(|e| e.to_string())
        };
        let observation = AttemptUsage::observed(
            field(50)?,
            field(20)?,
            field(2)?,
            UsageField::ABSENT,
            field(30)?,
            field(0)?,
            UsageField::ABSENT,
            UsageObservationPhase::Terminal,
        );
        let snapshot = AccountingSnapshot {
            session: "ses_summary".parse().map_err(|_| "session")?,
            last_seq: Some(2),
            events_read: 3,
            bytes_read: 500,
            enumeration_complete: true,
            operational_coverage_complete: false,
            attempts: vec![AccountingAttempt {
                request_cache: None,
                terminal_observed: false,
                operation: AccountingOperation::Compaction,
                send_permitted: false,
                unbilled: false,
                attempt: PhysicalAttemptId::new("summary").ok_or("attempt")?,
                step: StepNumber::new(1),
                selection: None,
                usage: grapt_types::usage::reconcile_usage(&[observation])
                    .map_err(|e| e.to_string())?,
                opening: None,
                first_block: None,
                step_terminal: None,
                completed_at: None,
            }],
        };
        let result =
            serde_json::to_value(report(snapshot, None, None)?).map_err(|e| e.to_string())?;
        assert_eq!(result["attempts"][0]["operation"], "compaction");
        assert!(result["attempts"][0]["model"].is_null());
        assert_eq!(result["attempts"][0]["cost"]["status"], "unavailable");
        assert_eq!(result["observed_subtotals"]["input_total"]["tokens"], 50);
        assert_eq!(result["observed_subtotals"]["cache_read"]["tokens"], 30);
        assert_eq!(result["session_totals"]["status"], "incomplete");
        Ok(())
    }

    #[test]
    fn unbilled_refused_cache_refresh_is_not_counted_as_unavailable_usage(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let field = |count| {
            TokenCount::new(count)
                .map(UsageField::reported)
                .map_err(|e| e.to_string())
        };
        let observed = AttemptUsage::observed(
            field(50)?,
            field(20)?,
            field(10)?,
            UsageField::ABSENT,
            field(30)?,
            field(0)?,
            UsageField::ABSENT,
            UsageObservationPhase::Terminal,
        );
        let snapshot = AccountingSnapshot {
            session: "ses_refused_refresh".parse().map_err(|_| "session")?,
            last_seq: Some(3),
            events_read: 3,
            bytes_read: 300,
            enumeration_complete: true,
            operational_coverage_complete: true,
            attempts: vec![
                AccountingAttempt {
                    request_cache: None,
                    terminal_observed: true,
                    operation: AccountingOperation::Assistant,
                    send_permitted: true,
                    unbilled: false,
                    attempt: PhysicalAttemptId::new("pat_observed").ok_or("attempt")?,
                    step: StepNumber::new(1),
                    selection: None,
                    usage: grapt_types::usage::reconcile_usage(&[observed])
                        .map_err(|e| e.to_string())?,
                    opening: None,
                    first_block: None,
                    step_terminal: Some(grapt_session::history::StepTerminal::Ended {
                        completion: grapt_types::ProviderCompletionDisposition::AssertedComplete,
                    }),
                    completed_at: None,
                },
                AccountingAttempt {
                    request_cache: None,
                    terminal_observed: true,
                    operation: AccountingOperation::CacheRefresh {
                        ceiling: Some(grapt_types::MoneyUsd::new(0.5).map_err(|e| e.to_string())?),
                    },
                    send_permitted: true,
                    unbilled: true,
                    attempt: PhysicalAttemptId::new("pat_refused_refresh").ok_or("attempt")?,
                    step: None,
                    selection: None,
                    usage: grapt_types::usage::reconcile_usage(&[]).map_err(|e| e.to_string())?,
                    opening: None,
                    first_block: None,
                    step_terminal: None,
                    completed_at: None,
                },
            ],
        };
        let result =
            serde_json::to_value(report(snapshot, None, None)?).map_err(|e| e.to_string())?;
        assert_eq!(result["attempts"][1]["usage_outcome"]["status"], "unbilled");
        assert_eq!(
            result["attempts"][1]["usage_outcome"]["reason"],
            "provider-refused-unbilled"
        );
        assert_eq!(result["session_totals"]["unavailable_usage_attempts"], 0);
        assert_eq!(result["session_totals"]["status"], "complete");
        assert_eq!(
            result["session_totals"]["tokens"]["input_total"],
            json!({"status": "observed", "tokens": 50})
        );
        assert_eq!(
            result["session_totals"]["tokens"]["output"],
            json!({"status": "observed", "tokens": 10})
        );
        Ok(())
    }

    #[test]
    fn refused_cache_refresh_only_keeps_session_token_totals_unavailable(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let snapshot = AccountingSnapshot {
            session: "ses_refused_only".parse().map_err(|_| "session")?,
            last_seq: Some(2),
            events_read: 2,
            bytes_read: 200,
            enumeration_complete: true,
            operational_coverage_complete: true,
            attempts: vec![AccountingAttempt {
                request_cache: None,
                terminal_observed: true,
                operation: AccountingOperation::CacheRefresh {
                    ceiling: Some(grapt_types::MoneyUsd::new(0.5).map_err(|e| e.to_string())?),
                },
                send_permitted: true,
                unbilled: true,
                attempt: PhysicalAttemptId::new("pat_refused_only").ok_or("attempt")?,
                step: None,
                selection: None,
                usage: grapt_types::usage::reconcile_usage(&[]).map_err(|e| e.to_string())?,
                opening: None,
                first_block: None,
                step_terminal: None,
                completed_at: None,
            }],
        };
        let result =
            serde_json::to_value(report(snapshot, None, None)?).map_err(|e| e.to_string())?;
        assert_eq!(result["session_totals"]["unavailable_usage_attempts"], 0);
        assert_eq!(result["session_totals"]["status"], "complete");
        let tokens = result["session_totals"]["tokens"]
            .as_object()
            .ok_or("tokens object")?;
        assert!(!tokens.is_empty());
        for (name, entry) in tokens {
            assert_eq!(
                entry["status"], "unavailable",
                "{name} became observed with null tokens: {entry}"
            );
        }
        assert_eq!(
            result["compaction_recovery"]["reconciled_attempts"]["total_unique"],
            1
        );
        assert_eq!(
            result["compaction_recovery"]["reconciled_attempts"]["cache_refresh"],
            1
        );
        assert_eq!(
            result["compaction_recovery"]["diagnostics"]["schema"],
            "grapt.context-diagnostics.v1"
        );
        assert!(result["compaction_recovery"]["diagnostics"]["mode"].is_null());
        assert_eq!(result["compaction_recovery"]["complete"], false);
        Ok(())
    }

    #[test]
    fn diagnostics_mode_reads_durable_request_cache_provenance_only(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use grapt_session::history::accounting::AccountingRequest;
        use grapt_store::event::request_cache::RequestCacheFact;
        use grapt_types::request_cache::ContextCompilerMode;

        for (recorded, expected) in [
            (Some(ContextCompilerMode::Compiler), json!("compiler")),
            (Some(ContextCompilerMode::Baseline), json!("baseline")),
            (None, Value::Null),
        ] {
            let attempt_id = PhysicalAttemptId::new("pat_mode_prov").ok_or("attempt")?;
            let step = StepNumber::new(1).ok_or("step")?;
            let snapshot = AccountingSnapshot {
                session: "ses_mode_prov".parse().map_err(|_| "session")?,
                last_seq: Some(1),
                events_read: 1,
                bytes_read: 100,
                enumeration_complete: true,
                operational_coverage_complete: true,
                attempts: vec![AccountingAttempt {
                    request_cache: Some(AccountingRequest {
                        fact: RequestCacheFact {
                            attempt: attempt_id.clone(),
                            step,
                            fingerprint: None,
                        },
                        boundary_reason: None,
                        wire_bytes: None,
                        stable_prefix_bytes: None,
                        compiler_mode: recorded,
                        seq: 0,
                        admitted_ms: 1000,
                        previous_attempt: None,
                        comparison: None,
                        previous_coding_attempt: None,
                        coding_comparison: None,
                    }),
                    terminal_observed: true,
                    operation: AccountingOperation::Assistant,
                    send_permitted: true,
                    unbilled: false,
                    attempt: attempt_id,
                    step: Some(step),
                    selection: None,
                    usage: grapt_types::usage::reconcile_usage(&[]).map_err(|e| e.to_string())?,
                    opening: None,
                    first_block: None,
                    step_terminal: None,
                    completed_at: None,
                }],
            };
            let result = serde_json::to_value(report(snapshot, None, None)?)?;
            assert_eq!(
                result["compaction_recovery"]["diagnostics"]["mode"],
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn diagnostics_mode_picks_greatest_request_seq_not_lexicographic_attempt_id(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use grapt_session::history::accounting::AccountingRequest;
        use grapt_store::event::request_cache::RequestCacheFact;
        use grapt_types::request_cache::ContextCompilerMode;

        let mk_attempt = |id: &str,
                          op: AccountingOperation,
                          seq: u64,
                          mode: ContextCompilerMode|
         -> Result<AccountingAttempt, Box<dyn std::error::Error>> {
            let attempt = PhysicalAttemptId::new(id).ok_or("attempt")?;
            let step = StepNumber::new(1).ok_or("step")?;
            Ok(AccountingAttempt {
                request_cache: Some(AccountingRequest {
                    fact: RequestCacheFact {
                        attempt: attempt.clone(),
                        step,
                        fingerprint: None,
                    },
                    boundary_reason: None,
                    wire_bytes: None,
                    stable_prefix_bytes: None,
                    compiler_mode: Some(mode),
                    seq,
                    admitted_ms: 1000 + i64::try_from(seq)?,
                    previous_attempt: None,
                    comparison: None,
                    previous_coding_attempt: None,
                    coding_comparison: None,
                }),
                terminal_observed: true,
                operation: op,
                send_permitted: true,
                unbilled: false,
                attempt,
                step: Some(step),
                selection: None,
                usage: grapt_types::usage::reconcile_usage(&[]).map_err(|e| e.to_string())?,
                opening: None,
                first_block: None,
                step_terminal: None,
                completed_at: None,
            })
        };

        // Attempts sorted lexicographically by ID: "aaa_attempt" (later seq=20, compiler)
        // precedes "zzz_attempt" (earlier seq=10, baseline); a later non-assistant
        // Compaction attempt at seq=30 in baseline must NOT override assistant priority.
        let snapshot = AccountingSnapshot {
            session: "ses_mode_seq".parse().map_err(|_| "session")?,
            last_seq: Some(30),
            events_read: 3,
            bytes_read: 300,
            enumeration_complete: true,
            operational_coverage_complete: true,
            attempts: vec![
                mk_attempt(
                    "aaa_attempt",
                    AccountingOperation::Assistant,
                    20,
                    ContextCompilerMode::Compiler,
                )?,
                mk_attempt(
                    "mmm_compaction",
                    AccountingOperation::Compaction,
                    30,
                    ContextCompilerMode::Baseline,
                )?,
                mk_attempt(
                    "zzz_attempt",
                    AccountingOperation::Assistant,
                    10,
                    ContextCompilerMode::Baseline,
                )?,
            ],
        };
        let result = serde_json::to_value(report(snapshot, None, None)?)?;
        assert_eq!(
            result["compaction_recovery"]["diagnostics"]["mode"],
            json!("compiler")
        );
        Ok(())
    }
}
