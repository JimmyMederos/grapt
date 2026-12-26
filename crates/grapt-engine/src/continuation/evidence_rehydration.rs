//! Single-call structured reference nominations, verified evidence snapshots,
//! symbol re-resolution, prefix/tail deduplication, and deterministic fallback
//! extraction for opaque provider compactions.

mod excerpt;
mod parse;

pub use excerpt::{extract_verified_file_excerpt, sha256_hex, truncate_utf8};
pub use parse::{extract_fallback_nominations, parse_nominations};

use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
use serde::{Deserialize, Serialize};

/// Maximum nominated references parsed or extracted per compaction.
pub const MAX_NOMINATIONS: usize = 8;
/// Maximum verified evidence items frozen into one compacted epoch.
pub const MAX_EVIDENCE_ITEMS: usize = 6;
/// Maximum rendered UTF-8 bytes of the frozen verified evidence message.
pub const MAX_EVIDENCE_BYTES: usize = 4096;
/// Maximum JSON artifact size when persisting or loading a frozen snapshot.
pub const MAX_EVIDENCE_SNAPSHOT_BYTES: u64 = 16 * 1024;
/// Maximum excerpt bytes per individual file or artifact item.
pub const MAX_ITEM_EXCERPT_BYTES: usize = 1200;
const MAX_SECTION_BYTES: usize = 16 * 1024;
const MAX_SECTION_LINES: usize = 64;
const UNRANGED_FALLBACK_READ_EXCERPT_LIMIT: usize = 4096;

pub const EVIDENCE_LABEL: &str = "[Harness-verified evidence snapshot from compaction boundary. Exact frozen excerpts; files on disk may have changed since compaction.]\n";

/// Where a reference nomination originated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NominationOrigin {
    Model,
    FallbackEdit,
    FallbackRead,
}

/// Workspace file reference nominated for host verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileNomination {
    pub path: String,
    pub start_line: Option<u64>,
    pub end_line: Option<u64>,
    pub symbol: Option<String>,
    pub reason: Option<String>,
    pub origin: NominationOrigin,
}

/// Session tool artifact reference nominated for host verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactNomination {
    pub call_id: Option<String>,
    pub artifact_id: Option<String>,
    pub reason: Option<String>,
}

/// Bounded set of references from one compaction boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReferenceNominations {
    pub files: Vec<FileNomination>,
    pub artifacts: Vec<ArtifactNomination>,
}

impl ReferenceNominations {
    pub fn len(&self) -> usize {
        self.files.len().saturating_add(self.artifacts.len())
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.artifacts.is_empty()
    }
}

/// Result of stripping and parsing the optional `## Verified References` block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedNominations {
    pub cleaned_summary: String,
    pub nominations: ReferenceNominations,
}

/// Verification status of one frozen evidence item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceStatus {
    Verified,
    Relocated,
    MetadataOnly,
    StaleMissing,
}

/// Kind of one frozen evidence item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceItemKind {
    File,
    Artifact,
}

/// Metadata for one frozen evidence item captured at compaction time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedEvidenceItem {
    pub kind: EvidenceItemKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_line: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<String>,
    pub status: EvidenceStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub excerpt_bytes: usize,
}

/// Frozen verified evidence persisted with one compaction epoch so later turns
/// and restarts replay the exact same bytes without touching the disk again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedEvidenceSnapshot {
    pub version: u32,
    pub items: Vec<VerifiedEvidenceItem>,
    pub rendered: String,
}

impl VerifiedEvidenceSnapshot {
    pub const CURRENT_VERSION: u32 = 1;

    pub fn as_input_item(&self) -> CodexInputItem {
        CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content: self.rendered.clone(),
        })
    }
}

/// Outcome returned by [`EvidenceVerifyHost::verify_file`].
/// Denied, secret, or out-of-workspace paths MUST return `None` instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifiedFileResult {
    Excerpt {
        path: String,
        start_line: u64,
        end_line: u64,
        symbol: Option<String>,
        relocated: bool,
        sha256: String,
        reason: Option<String>,
        numbered_excerpt: String,
        raw_excerpt: String,
    },
    MetadataOnly {
        path: String,
        total_lines: u64,
        byte_len: usize,
        sha256: String,
        reason: Option<String>,
    },
    Stale {
        path: String,
        sha256: Option<String>,
        symbol: Option<String>,
        reason: Option<String>,
        detail: String,
    },
}

/// Outcome returned by [`EvidenceVerifyHost::verify_artifact`].
/// Cross-session, hidden, or unknown artifacts MUST return `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedArtifactResult {
    pub call_id: String,
    pub artifact_id: Option<String>,
    pub reason: Option<String>,
    pub excerpt: String,
}

/// Host seam that enforces workspace containment, read permissions, secret-file
/// exclusion, session-owned artifact lookup, and live disk freshness.
pub trait EvidenceVerifyHost {
    fn verify_file(&self, nomination: &FileNomination) -> Option<VerifiedFileResult>;
    fn verify_artifact(&self, nomination: &ArtifactNomination) -> Option<VerifiedArtifactResult>;
}

/// Verify nominated references through `host`, deduplicate against preserved
/// prefix/tail `existing_items`, and enforce strict item and byte caps.
pub fn build_verified_evidence_snapshot(
    nominations: &ReferenceNominations,
    host: &dyn EvidenceVerifyHost,
    existing_items: &[&CodexInputItem],
    max_items: usize,
    max_bytes: usize,
) -> Option<VerifiedEvidenceSnapshot> {
    if nominations.is_empty() {
        return None;
    }
    let item_cap = max_items.min(MAX_EVIDENCE_ITEMS);
    let byte_cap = max_bytes.min(MAX_EVIDENCE_BYTES);
    if item_cap == 0 || byte_cap <= EVIDENCE_LABEL.len() {
        return None;
    }
    let haystack = collect_existing_texts(existing_items);
    let mut items = Vec::new();
    let mut rendered = String::from(EVIDENCE_LABEL);

    for nomination in &nominations.files {
        if items.len() >= item_cap {
            break;
        }
        let Some(verified) = host.verify_file(nomination) else {
            continue;
        };
        if let Some((meta, block)) =
            format_file_result(verified, &haystack, byte_cap.saturating_sub(rendered.len()))
        {
            rendered.push_str(&block);
            items.push(meta);
        }
    }

    for nomination in &nominations.artifacts {
        if items.len() >= item_cap {
            break;
        }
        let Some(verified) = host.verify_artifact(nomination) else {
            continue;
        };
        if !verified.excerpt.trim().is_empty() && already_present(&haystack, &verified.excerpt) {
            continue;
        }
        let header = match &verified.artifact_id {
            Some(art) => format!("--- artifact: {art} (call:{}) ---\n", verified.call_id),
            None => format!("--- tool-output: call:{} ---\n", verified.call_id),
        };
        let remaining = byte_cap.saturating_sub(rendered.len());
        if remaining <= header.len() + 16 {
            continue;
        }
        let max_body = (remaining - header.len()).min(MAX_ITEM_EXCERPT_BYTES);
        let body = truncate_utf8(&verified.excerpt, max_body);
        let mut block = format!("{header}{body}");
        if !block.ends_with('\n') && rendered.len() + block.len() < byte_cap {
            block.push('\n');
        }
        if rendered.len() + block.len() <= byte_cap {
            rendered.push_str(&block);
            items.push(VerifiedEvidenceItem {
                kind: EvidenceItemKind::Artifact,
                path: None,
                start_line: None,
                end_line: None,
                symbol: None,
                sha256: None,
                call_id: Some(verified.call_id),
                artifact_id: verified.artifact_id,
                status: EvidenceStatus::Verified,
                reason: verified.reason,
                excerpt_bytes: body.len(),
            });
        }
    }

    if items.is_empty() {
        return None;
    }
    Some(VerifiedEvidenceSnapshot {
        version: VerifiedEvidenceSnapshot::CURRENT_VERSION,
        items,
        rendered,
    })
}

fn format_file_result(
    verified: VerifiedFileResult,
    haystack: &[&str],
    remaining: usize,
) -> Option<(VerifiedEvidenceItem, String)> {
    match verified {
        VerifiedFileResult::Excerpt {
            path,
            start_line,
            end_line,
            symbol,
            relocated,
            sha256,
            reason,
            numbered_excerpt,
            raw_excerpt,
        } => {
            if !raw_excerpt.trim().is_empty() && already_present(haystack, &raw_excerpt) {
                return None;
            }
            let header = file_excerpt_header(
                &path,
                start_line,
                end_line,
                &sha256,
                symbol.as_deref(),
                relocated,
            );
            if remaining <= header.len() + 16 {
                return None;
            }
            let body = truncate_utf8(&numbered_excerpt, remaining - header.len());
            let block = format!("{header}{body}");
            let status = if relocated {
                EvidenceStatus::Relocated
            } else {
                EvidenceStatus::Verified
            };
            Some((
                file_evidence_item(
                    path,
                    Some((start_line, end_line)),
                    symbol,
                    Some(sha256),
                    status,
                    reason,
                    body.len(),
                ),
                block,
            ))
        }
        VerifiedFileResult::MetadataOnly {
            path,
            total_lines,
            byte_len,
            sha256,
            reason,
        } => {
            let short = short_sha(&sha256);
            let block = format!(
                "--- file: {path} (verified on disk: {total_lines} lines, {byte_len} bytes, sha256:{short}) ---\n"
            );
            (block.len() <= remaining).then_some((
                file_evidence_item(
                    path,
                    None,
                    None,
                    Some(sha256),
                    EvidenceStatus::MetadataOnly,
                    reason,
                    0,
                ),
                block,
            ))
        }
        VerifiedFileResult::Stale {
            path,
            sha256,
            symbol,
            reason,
            detail,
        } => {
            let block = format!("--- file: {path} [stale/missing on disk: {detail}] ---\n");
            (block.len() <= remaining).then_some((
                file_evidence_item(
                    path,
                    None,
                    symbol,
                    sha256,
                    EvidenceStatus::StaleMissing,
                    reason,
                    0,
                ),
                block,
            ))
        }
    }
}

fn file_excerpt_header(
    path: &str,
    start_line: u64,
    end_line: u64,
    sha256: &str,
    symbol: Option<&str>,
    relocated: bool,
) -> String {
    let short = short_sha(sha256);
    let mut header = format!("--- file: {path}:{start_line}-{end_line} (sha256:{short}");
    if let Some(sym) = symbol {
        header.push_str(", symbol:");
        header.push_str(sym);
        if relocated {
            header.push_str(" [relocated]");
        }
    }
    header.push_str(") ---\n");
    header
}

fn file_evidence_item(
    path: String,
    lines: Option<(u64, u64)>,
    symbol: Option<String>,
    sha256: Option<String>,
    status: EvidenceStatus,
    reason: Option<String>,
    excerpt_bytes: usize,
) -> VerifiedEvidenceItem {
    VerifiedEvidenceItem {
        kind: EvidenceItemKind::File,
        path: Some(path),
        start_line: lines.map(|(s, _)| s),
        end_line: lines.map(|(_, e)| e),
        symbol,
        sha256,
        call_id: None,
        artifact_id: None,
        status,
        reason,
        excerpt_bytes,
    }
}

fn collect_existing_texts<'a>(existing_items: &'a [&'a CodexInputItem]) -> Vec<&'a str> {
    existing_items
        .iter()
        .filter_map(|item| match item {
            CodexInputItem::Message(msg) => Some(msg.content.as_str()),
            CodexInputItem::ToolOutput { output, .. } => Some(output.as_str()),
            CodexInputItem::ImageUser { text, .. } => Some(text.as_str()),
            CodexInputItem::ImageToolOutput { output, .. } => Some(output.as_str()),
            _ => None,
        })
        .collect()
}

fn already_present(haystack: &[&str], needle: &str) -> bool {
    let trimmed = needle.trim();
    !trimmed.is_empty() && haystack.iter().any(|text| text.contains(trimmed))
}

fn short_sha(sha256: &str) -> &str {
    &sha256[..sha256.len().min(12)]
}

#[derive(Debug, thiserror::Error)]
pub enum SnapshotCodecError {
    #[error("verified evidence snapshot JSON is invalid: {0}")]
    InvalidJson(#[from] serde_json::Error),
    #[error("unsupported verified evidence snapshot version {0}")]
    UnsupportedVersion(u32),
    #[error("verified evidence snapshot exceeds item or byte bounds")]
    BoundsExceeded,
}

pub fn encode_snapshot(snapshot: &VerifiedEvidenceSnapshot) -> Result<String, SnapshotCodecError> {
    if snapshot.version != VerifiedEvidenceSnapshot::CURRENT_VERSION {
        return Err(SnapshotCodecError::UnsupportedVersion(snapshot.version));
    }
    if snapshot.items.len() > MAX_EVIDENCE_ITEMS
        || snapshot.rendered.is_empty()
        || snapshot.rendered.len() > MAX_EVIDENCE_BYTES
    {
        return Err(SnapshotCodecError::BoundsExceeded);
    }
    Ok(serde_json::to_string(snapshot)?)
}

pub fn decode_snapshot(raw: &str) -> Result<VerifiedEvidenceSnapshot, SnapshotCodecError> {
    let snapshot: VerifiedEvidenceSnapshot = serde_json::from_str(raw)?;
    if snapshot.version != VerifiedEvidenceSnapshot::CURRENT_VERSION {
        return Err(SnapshotCodecError::UnsupportedVersion(snapshot.version));
    }
    if snapshot.items.len() > MAX_EVIDENCE_ITEMS
        || snapshot.rendered.is_empty()
        || snapshot.rendered.len() > MAX_EVIDENCE_BYTES
    {
        return Err(SnapshotCodecError::BoundsExceeded);
    }
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_provider::{CodexToolText, ToolName};
    use grapt_types::ToolCallId;

    struct MapHost {
        files: std::collections::BTreeMap<String, String>,
        artifacts: std::collections::BTreeMap<String, (String, Option<String>, String)>,
    }

    impl EvidenceVerifyHost for MapHost {
        fn verify_file(&self, nomination: &FileNomination) -> Option<VerifiedFileResult> {
            let content = self.files.get(&nomination.path)?;
            Some(extract_verified_file_excerpt(
                &nomination.path,
                content,
                nomination,
            ))
        }

        fn verify_artifact(
            &self,
            nomination: &ArtifactNomination,
        ) -> Option<VerifiedArtifactResult> {
            let key = nomination
                .artifact_id
                .as_deref()
                .or(nomination.call_id.as_deref())?;
            let (call_id, artifact_id, excerpt) = self.artifacts.get(key)?;
            Some(VerifiedArtifactResult {
                call_id: call_id.clone(),
                artifact_id: artifact_id.clone(),
                reason: nomination.reason.clone(),
                excerpt: excerpt.clone(),
            })
        }
    }

    #[test]
    fn parse_nominations_handles_valid_malformed_freeform_and_oversized() {
        let freeform = "## Current User Request\n- Fix bug\n\n## Next Action\n1. Edit file";
        let parsed = parse_nominations(freeform);
        assert_eq!(parsed.cleaned_summary, freeform);
        assert!(parsed.nominations.is_empty());

        let valid = concat!(
            "## Current User Request\n- Fix parser\n\n",
            "## Verified References\n",
            "```json\n",
            r#"{"files":[{"path":"src/lib.rs","start_line":10,"end_line":20,"symbol":"parse_it","reason":"active edit"}],"artifacts":[{"artifact_id":"art_42","call_id":"call_7","reason":"failing test"}]}"#,
            "\n```\n"
        );
        let parsed = parse_nominations(valid);
        assert!(!parsed.cleaned_summary.contains("Verified References"));
        assert_eq!(
            parsed.cleaned_summary,
            "## Current User Request\n- Fix parser"
        );
        assert_eq!(parsed.nominations.files.len(), 1);
        assert_eq!(parsed.nominations.files[0].path, "src/lib.rs");
        assert_eq!(
            parsed.nominations.files[0].symbol.as_deref(),
            Some("parse_it")
        );
        assert_eq!(parsed.nominations.artifacts.len(), 1);
        assert_eq!(
            parsed.nominations.artifacts[0].artifact_id.as_deref(),
            Some("art_42")
        );

        let malformed =
            "## Current State\n- ok\n\n## Verified References\n- {not valid json\n- (none)\n";
        let parsed = parse_nominations(malformed);
        assert_eq!(parsed.cleaned_summary, "## Current State\n- ok");
        assert!(parsed.nominations.is_empty());

        let oversized = format!(
            "## Current State\n- ok\n\n## Verified References\n{}",
            "x".repeat(MAX_SECTION_BYTES + 64)
        );
        let parsed = parse_nominations(&oversized);
        assert_eq!(parsed.cleaned_summary, "## Current State\n- ok");
        assert!(parsed.nominations.is_empty());

        let mut many = String::from("## Current State\n- ok\n\n## Verified References\n");
        for i in 0..15 {
            many.push_str(&format!("- src/f{i}.rs:1-10\n"));
        }
        let parsed = parse_nominations(&many);
        assert_eq!(parsed.nominations.len(), MAX_NOMINATIONS);
    }

    #[test]
    fn fallback_extraction_prioritizes_failures_and_edits_over_reads() -> Result<(), String> {
        let mk_call = |id: &str, tool: &str, args: &str| -> Result<CodexInputItem, String> {
            Ok(CodexInputItem::ToolCall {
                call: ToolCallId::new(id).ok_or("call")?,
                tool: ToolName::new(tool).ok_or("tool")?,
                arguments: CodexToolText::try_new(args.to_owned()).map_err(|e| e.to_string())?,
            })
        };
        let mk_out = |id: &str, out: &str, is_error: bool| -> Result<CodexInputItem, String> {
            Ok(CodexInputItem::ToolOutput {
                call: ToolCallId::new(id).ok_or("call")?,
                output: CodexToolText::try_new(out.to_owned()).map_err(|e| e.to_string())?,
                is_error,
            })
        };
        let replaced = vec![
            mk_call(
                "c1",
                "read",
                r#"{"path":"src/old.rs","offset":5,"limit":10}"#,
            )?,
            mk_call("c2", "edit", r#"{"path":"src/active.rs"}"#)?,
            mk_call("c3", "shell", r#"{"command":"cargo test"}"#)?,
            mk_out("c3", "FAIL see artifact art_fail_99", true)?,
        ];
        let noms = extract_fallback_nominations(&replaced, MAX_NOMINATIONS);
        assert_eq!(noms.artifacts.len(), 1);
        assert_eq!(noms.artifacts[0].call_id.as_deref(), Some("c3"));
        assert_eq!(
            noms.artifacts[0].artifact_id.as_deref(),
            Some("art_fail_99")
        );
        assert_eq!(noms.files.len(), 2);
        assert_eq!(noms.files[0].path, "src/active.rs");
        assert_eq!(noms.files[0].origin, NominationOrigin::FallbackEdit);
        assert_eq!(noms.files[1].path, "src/old.rs");
        assert_eq!(noms.files[1].start_line, Some(5));
        assert_eq!(noms.files[1].end_line, Some(14));
        Ok(())
    }

    #[test]
    fn dedup_symbol_relocation_and_budget_capping_work() -> Result<(), String> {
        let mut files = std::collections::BTreeMap::new();
        files.insert(
            "src/moved.rs".to_owned(),
            (1..=40)
                .map(|i| {
                    if i == 25 {
                        "pub fn target_symbol() -> u32 { 42 }".to_owned()
                    } else {
                        format!("// filler line {i}")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n"),
        );
        files.insert(
            "src/dup.rs".to_owned(),
            "fn already_in_tail() {}".to_owned(),
        );
        files.insert("src/big.rs".to_owned(), "let v = 1;\n".repeat(400));
        let host = MapHost {
            files,
            artifacts: std::collections::BTreeMap::new(),
        };
        let nominations = ReferenceNominations {
            files: vec![
                FileNomination {
                    path: "src/moved.rs".to_owned(),
                    start_line: Some(1),
                    end_line: Some(5),
                    symbol: Some("target_symbol".to_owned()),
                    reason: Some("shifted".to_owned()),
                    origin: NominationOrigin::Model,
                },
                FileNomination {
                    path: "src/dup.rs".to_owned(),
                    start_line: Some(1),
                    end_line: Some(1),
                    symbol: None,
                    reason: None,
                    origin: NominationOrigin::Model,
                },
                FileNomination {
                    path: "src/big.rs".to_owned(),
                    start_line: Some(1),
                    end_line: Some(40),
                    symbol: None,
                    reason: None,
                    origin: NominationOrigin::Model,
                },
            ],
            artifacts: Vec::new(),
        };
        let tail_item = CodexInputItem::Message(InputMessage {
            role: MessageRole::Assistant,
            content: "saw fn already_in_tail() {} earlier".to_owned(),
        });
        let snapshot = build_verified_evidence_snapshot(
            &nominations,
            &host,
            &[&tail_item],
            MAX_EVIDENCE_ITEMS,
            1024,
        )
        .ok_or("expected snapshot")?;
        assert!(snapshot.rendered.len() <= 1024);
        assert!(snapshot.rendered.contains("target_symbol"));
        assert!(snapshot.rendered.contains("[relocated]"));
        assert!(!snapshot.rendered.contains("already_in_tail"));
        assert_eq!(snapshot.items[0].status, EvidenceStatus::Relocated);
        assert_eq!(snapshot.items[0].start_line, Some(25));
        let encoded = encode_snapshot(&snapshot).map_err(|e| e.to_string())?;
        assert_eq!(
            decode_snapshot(&encoded).map_err(|e| e.to_string())?,
            snapshot
        );
        Ok(())
    }
}
