//! Pure 5-call and 10-call post-compaction recovery window aggregation over
//! scanned compaction boundaries, settled tool calls, and coding attempts.

use std::collections::{HashMap, HashSet};

use grapt_types::request_cache::RequestHash;
use grapt_types::PhysicalAttemptId;

use crate::history::accounting_model::{
    AccountingAttempt, AccountingOperation, AccountingSnapshot,
};
use crate::history::compaction_eval::{
    CompactionBoundary, CompactionBoundaryEval, CompactionEvalSnapshot, CompactionLifecycleCounts,
    CompactionRecoveryWindow, EvalScan, SettledToolCall, ToolActionClass,
};

struct CodingCall<'a> {
    seq: u64,
    attempt: &'a AccountingAttempt,
}

struct PreReadState {
    output_digest: Option<String>,
    invalidated_without_digest: bool,
}

#[derive(Default)]
struct WindowUsageTally {
    fresh_input_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_share: Option<f64>,
    missing_usage_attempts: u32,
    missing_fingerprint_attempts: u32,
}

#[derive(Default)]
struct WindowToolTally {
    unchanged_reread_count: u32,
    repeated_search_count: u32,
    shell_tool_calls: u32,
    calls_to_next_substantive_action: Option<u32>,
    wall_ms_to_next_substantive_action: Option<i64>,
}

fn coding_call_seq(attempt: &AccountingAttempt) -> Option<u64> {
    attempt
        .request_cache
        .as_ref()
        .map(|r| r.seq)
        .or_else(|| attempt.opening.as_ref().map(|p| p.seq))
        .or_else(|| attempt.first_block.as_ref().map(|p| p.seq))
}

fn add_opt(acc: &mut Option<u64>, value: Option<u64>) {
    if let Some(v) = value {
        *acc = Some(acc.unwrap_or(0).saturating_add(v));
    }
}

pub(super) fn build_eval(
    mut scan: EvalScan,
    snapshot: &AccountingSnapshot,
) -> CompactionEvalSnapshot {
    scan.boundaries.sort_by_key(|b| b.seq);
    scan.settled_tools.sort_by_key(|t| t.seq);

    let mut coding_calls: Vec<CodingCall<'_>> = snapshot
        .attempts
        .iter()
        .filter(|a| a.operation == AccountingOperation::Assistant)
        .filter_map(|attempt| {
            Some(CodingCall {
                seq: coding_call_seq(attempt)?,
                attempt,
            })
        })
        .collect();
    coding_calls.sort_by(|a, b| {
        a.seq
            .cmp(&b.seq)
            .then_with(|| a.attempt.attempt.as_str().cmp(b.attempt.attempt.as_str()))
    });

    let succeeded = scan.boundaries.len() as u64;
    let call_started_groups = scan.compaction_call_counts.len() as u64;
    let started = scan.started_events.max(call_started_groups).max(succeeded);
    let mut fallback_ids: HashSet<&str> = scan
        .compaction_call_counts
        .iter()
        .filter_map(|(id, &count)| (count > 1).then_some(id.as_str()))
        .collect();
    for boundary in &scan.boundaries {
        if let Some(id) = boundary.compaction_id.as_deref() {
            let completed = scan
                .compaction_completed_calls
                .get(id)
                .copied()
                .unwrap_or(0);
            if completed == 0 {
                fallback_ids.insert(id);
            }
        }
    }
    let fallback_used = fallback_ids.len() as u64;

    let eval_complete = scan.complete && snapshot.enumeration_complete;
    let mut boundaries = Vec::with_capacity(scan.boundaries.len());
    for (idx, boundary) in scan.boundaries.iter().enumerate() {
        let next_boundary_seq = scan.boundaries.get(idx + 1).map(|b| b.seq);
        let epoch_calls: Vec<&CodingCall<'_>> = coding_calls
            .iter()
            .filter(|call| {
                call.seq > boundary.seq && next_boundary_seq.is_none_or(|next| call.seq < next)
            })
            .collect();
        let window_5 = compute_window(
            5,
            boundary,
            next_boundary_seq,
            eval_complete,
            &epoch_calls,
            &scan.settled_tools,
        );
        let window_10 = compute_window(
            10,
            boundary,
            next_boundary_seq,
            eval_complete,
            &epoch_calls,
            &scan.settled_tools,
        );
        boundaries.push(CompactionBoundaryEval {
            seq: boundary.seq,
            committed_ms: boundary.committed_ms,
            compaction_id: boundary.compaction_id.clone(),
            trigger: boundary.trigger.clone(),
            window_5,
            window_10,
        });
    }

    CompactionEvalSnapshot {
        boundaries,
        lifecycle: CompactionLifecycleCounts {
            started,
            succeeded,
            fallback_used,
            failed: scan.failed_events,
            unfittable: (scan.unfittable_events > 0).then_some(scan.unfittable_events),
        },
        rows_read: scan.rows_read,
        bytes_read: scan.bytes_read,
        complete: eval_complete,
    }
}

fn tally_window_usage<'a>(
    window_calls: &[&'a CodingCall<'a>],
) -> (WindowUsageTally, HashMap<&'a PhysicalAttemptId, u32>) {
    let mut tally = WindowUsageTally::default();
    let mut share_cache_read: u64 = 0;
    let mut share_inclusive_input: u64 = 0;
    let mut share_observed: u32 = 0;
    let mut attempt_indices = HashMap::new();

    for (idx, call) in window_calls.iter().enumerate() {
        attempt_indices.insert(&call.attempt.attempt, (idx + 1) as u32);
        let usage = &call.attempt.usage;
        let fresh = usage.input_fresh().map(|f| f.count().value());
        let cache_read = usage.cache_read().map(|f| f.count().value());
        let cache_write = usage.cache_write().map(|f| f.count().value());
        let output = usage.output().map(|f| f.count().value());
        let input_total = usage.input_total().map(|f| f.count().value());
        let inclusive_input = input_total.or_else(|| {
            fresh
                .zip(cache_read)
                .map(|(f, r)| f.saturating_add(r).saturating_add(cache_write.unwrap_or(0)))
        });

        if input_total.is_none()
            && fresh.is_none()
            && cache_read.is_none()
            && cache_write.is_none()
            && output.is_none()
        {
            tally.missing_usage_attempts = tally.missing_usage_attempts.saturating_add(1);
        } else {
            add_opt(&mut tally.fresh_input_tokens, fresh);
            add_opt(&mut tally.cache_read_tokens, cache_read);
            add_opt(&mut tally.cache_write_tokens, cache_write);
            add_opt(&mut tally.output_tokens, output);
            if let (Some(cr), Some(inc)) = (cache_read, inclusive_input) {
                share_cache_read = share_cache_read.saturating_add(cr);
                share_inclusive_input = share_inclusive_input.saturating_add(inc);
                share_observed = share_observed.saturating_add(1);
            }
        }
        if call
            .attempt
            .request_cache
            .as_ref()
            .and_then(|r| r.fact.fingerprint.as_ref())
            .is_none()
        {
            tally.missing_fingerprint_attempts =
                tally.missing_fingerprint_attempts.saturating_add(1);
        }
    }

    // Never fake 0% when denominator is 0 or cache-read usage is unreported.
    tally.cache_read_share = (share_observed > 0 && share_inclusive_input > 0)
        .then_some(share_cache_read as f64 / share_inclusive_input as f64);
    (tally, attempt_indices)
}

fn collect_pre_compaction_tools(
    boundary_seq: u64,
    settled_tools: &[SettledToolCall],
) -> (HashMap<RequestHash, PreReadState>, HashSet<RequestHash>) {
    let mut pre_reads: HashMap<RequestHash, PreReadState> = HashMap::new();
    let mut pre_searches: HashSet<RequestHash> = HashSet::new();
    for tool in settled_tools.iter().filter(|t| t.seq < boundary_seq) {
        match tool.class {
            ToolActionClass::Read if tool.completed => {
                if let Some(digest) = tool.target_digest {
                    pre_reads.insert(
                        digest,
                        PreReadState {
                            output_digest: tool.output_digest.clone(),
                            invalidated_without_digest: false,
                        },
                    );
                }
            }
            ToolActionClass::Search if tool.completed => {
                if let Some(digest) = tool.target_digest {
                    pre_searches.insert(digest);
                }
            }
            ToolActionClass::Substantive if tool.completed => {
                for state in pre_reads.values_mut() {
                    if state.output_digest.is_none() {
                        state.invalidated_without_digest = true;
                    }
                }
            }
            ToolActionClass::Read
            | ToolActionClass::Search
            | ToolActionClass::Substantive
            | ToolActionClass::Other => {}
        }
    }
    (pre_reads, pre_searches)
}

fn tally_window_tools(
    boundary: &CompactionBoundary,
    window_end_seq: Option<u64>,
    window_calls: &[&CodingCall<'_>],
    attempt_indices: &HashMap<&PhysicalAttemptId, u32>,
    settled_tools: &[SettledToolCall],
) -> WindowToolTally {
    let (pre_reads, mut seen_searches) = collect_pre_compaction_tools(boundary.seq, settled_tools);
    let mut post_mutated = false;
    let mut tally = WindowToolTally::default();

    for tool in settled_tools.iter().filter(|t| {
        t.seq > boundary.seq
            && window_end_seq.is_none_or(|end| t.seq < end)
            && (t
                .attempt
                .as_ref()
                .is_some_and(|id| attempt_indices.contains_key(id))
                || (!window_calls.is_empty() && t.attempt.is_none()))
    }) {
        if tool.is_shell {
            tally.shell_tool_calls = tally.shell_tool_calls.saturating_add(1);
        }
        match tool.class {
            ToolActionClass::Read if tool.completed => {
                if let Some(digest) = tool.target_digest {
                    if let Some(pre) = pre_reads.get(&digest) {
                        let unchanged = match (&pre.output_digest, &tool.output_digest) {
                            (Some(before), Some(after)) => before == after,
                            (None, None) => !pre.invalidated_without_digest && !post_mutated,
                            (Some(_), None) | (None, Some(_)) => false,
                        };
                        if unchanged {
                            tally.unchanged_reread_count =
                                tally.unchanged_reread_count.saturating_add(1);
                        }
                    }
                }
            }
            ToolActionClass::Search if tool.completed => {
                if let Some(digest) = tool.target_digest {
                    if !seen_searches.insert(digest) {
                        tally.repeated_search_count = tally.repeated_search_count.saturating_add(1);
                    }
                }
            }
            ToolActionClass::Substantive if tool.completed => {
                post_mutated = true;
                if tally.calls_to_next_substantive_action.is_none() {
                    tally.calls_to_next_substantive_action = tool
                        .attempt
                        .as_ref()
                        .and_then(|id| attempt_indices.get(id).copied())
                        .or_else(|| {
                            window_calls
                                .iter()
                                .rposition(|c| c.seq <= tool.seq)
                                .map(|i| (i + 1) as u32)
                        });
                    tally.wall_ms_to_next_substantive_action = tool
                        .created_ms
                        .checked_sub(boundary.committed_ms)
                        .filter(|&delta| delta >= 0);
                }
            }
            ToolActionClass::Read
            | ToolActionClass::Search
            | ToolActionClass::Substantive
            | ToolActionClass::Other => {}
        }
    }
    tally
}

fn compute_window(
    window_size: usize,
    boundary: &CompactionBoundary,
    next_boundary_seq: Option<u64>,
    eval_complete: bool,
    epoch_calls: &[&CodingCall<'_>],
    settled_tools: &[SettledToolCall],
) -> CompactionRecoveryWindow {
    let slice_len = epoch_calls.len().min(window_size);
    let window_calls = &epoch_calls[..slice_len];
    let window_end_seq = epoch_calls
        .get(window_size)
        .map(|call| call.seq)
        .or(next_boundary_seq);

    let (usage, attempt_indices) = tally_window_usage(window_calls);
    let tools = tally_window_tools(
        boundary,
        window_end_seq,
        window_calls,
        &attempt_indices,
        settled_tools,
    );
    let reread_scope = if tools.shell_tool_calls > 0 {
        "direct-read-tools-raw-args-shell-unattributed"
    } else {
        "direct-read-tools-raw-args-only"
    };

    CompactionRecoveryWindow {
        window_calls: window_size as u32,
        observed_calls: slice_len as u32,
        fresh_input_tokens: usage.fresh_input_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        output_tokens: usage.output_tokens,
        cache_read_share: usage.cache_read_share,
        unchanged_reread_count: tools.unchanged_reread_count,
        repeated_search_count: tools.repeated_search_count,
        shell_tool_calls: tools.shell_tool_calls,
        reread_scope,
        calls_to_next_substantive_action: tools.calls_to_next_substantive_action,
        wall_ms_to_next_substantive_action: tools.wall_ms_to_next_substantive_action,
        calls_to_next_compaction: next_boundary_seq.map(|_| epoch_calls.len() as u32),
        early_completion: eval_complete
            .then_some(next_boundary_seq.is_none() && epoch_calls.len() < window_size),
        missing_usage_attempts: usage.missing_usage_attempts,
        missing_fingerprint_attempts: usage.missing_fingerprint_attempts,
    }
}
