//! Lock-free, zero-network closed-enum diagnostics for Context Compiler
//! compaction, prefix-break attribution, and post-compaction recovery.
//!
//! Exports contain ONLY allowlisted static counter labels, integer counts,
//! and closed mode/family tags — never prompts, file paths, tool arguments,
//! or raw error strings.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use grapt_types::request_cache::{ContextCompilerMode, ContextDiagnosticKind};
use grapt_types::tool_lens::ModelToolFamily;
use serde::Serialize;

pub const CONTEXT_DIAGNOSTICS_SCHEMA: &str = "grapt.context-diagnostics.v1";

/// Lock-free local-only diagnostic counters mirroring [`crate::tool_lens::LensDiagnostics`].
#[derive(Debug, Default)]
pub struct ContextDiagnostics {
    counters: [AtomicU64; ContextDiagnosticKind::COUNT],
}

/// Strictly allowlisted JSON export (`grapt.context-diagnostics.v1`).
/// Structurally incapable of holding dynamic user strings, paths, or errors.
/// `mode` is `None` when not durably recorded for an offline session report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContextDiagnosticsExport {
    pub schema: &'static str,
    pub mode: Option<&'static str>,
    pub family: &'static str,
    pub counters: BTreeMap<&'static str, u64>,
}

impl ContextDiagnostics {
    pub fn record(&self, kind: ContextDiagnosticKind) {
        self.counters[kind.index()].fetch_add(1, Ordering::Relaxed);
    }

    pub fn add(&self, kind: ContextDiagnosticKind, delta: u64) {
        if delta > 0 {
            self.counters[kind.index()].fetch_add(delta, Ordering::Relaxed);
        }
    }

    pub fn count(&self, kind: ContextDiagnosticKind) -> u64 {
        self.counters[kind.index()].load(Ordering::Relaxed)
    }

    pub fn export(
        &self,
        mode: Option<ContextCompilerMode>,
        family: ModelToolFamily,
    ) -> ContextDiagnosticsExport {
        let mut counters = BTreeMap::new();
        for &kind in ContextDiagnosticKind::ALL {
            counters.insert(kind.as_str(), self.count(kind));
        }
        ContextDiagnosticsExport {
            schema: CONTEXT_DIAGNOSTICS_SCHEMA,
            mode: mode.map(ContextCompilerMode::as_str),
            family: family.as_str(),
            counters,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn export_contains_only_allowlisted_static_keys_and_integer_counts(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let diag = ContextDiagnostics::default();
        diag.record(ContextDiagnosticKind::CompactionStarted);
        diag.record(ContextDiagnosticKind::CompactionSucceeded);
        diag.add(ContextDiagnosticKind::PrefixBreakAvoidable, 3);
        diag.add(ContextDiagnosticKind::PostCompactionUnchangedReread, 2);

        assert_eq!(diag.count(ContextDiagnosticKind::CompactionStarted), 1);
        assert_eq!(diag.count(ContextDiagnosticKind::PrefixBreakAvoidable), 3);

        let exported = diag.export(
            Some(ContextCompilerMode::Compiler),
            ModelToolFamily::GptCodex,
        );
        let value = serde_json::to_value(&exported)?;
        let root = value.as_object().ok_or("root object")?;

        let expected_root: BTreeSet<&str> = ["schema", "mode", "family", "counters"].into();
        let actual_root: BTreeSet<&str> = root.keys().map(String::as_str).collect();
        assert_eq!(actual_root, expected_root);
        assert_eq!(root["schema"], CONTEXT_DIAGNOSTICS_SCHEMA);
        assert_eq!(root["mode"], "compiler");
        assert_eq!(root["family"], "gpt-codex");

        let offline = serde_json::to_value(diag.export(None, ModelToolFamily::Unknown))?;
        assert!(offline["mode"].is_null());

        let counters = root["counters"].as_object().ok_or("counters object")?;
        let expected_keys: BTreeSet<&str> = ContextDiagnosticKind::ALL
            .iter()
            .map(|k| k.as_str())
            .collect();
        let actual_keys: BTreeSet<&str> = counters.keys().map(String::as_str).collect();
        assert_eq!(actual_keys, expected_keys);
        for (key, count) in counters {
            assert!(
                count.is_u64(),
                "counter {key} must be a non-negative integer"
            );
        }
        assert_eq!(counters["context_compaction_started"], 1);
        assert_eq!(counters["context_compaction_succeeded"], 1);
        assert_eq!(counters["context_prefix_break_avoidable"], 3);
        assert_eq!(counters["context_post_compaction_unchanged_reread"], 2);
        assert_eq!(counters["context_compaction_unfittable"], 0);
        Ok(())
    }
}
