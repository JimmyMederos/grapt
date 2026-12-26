//! Grapt-verified rehydration host enforcing workspace containment, read
//! permissions, secret-file exclusions, session-owned artifact lookup, and
//! bounded on-disk SHA-256 freshness / symbol re-resolution.

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};

use grapt_engine::continuation::evidence_rehydration::{
    build_verified_evidence_snapshot, encode_snapshot, extract_verified_file_excerpt,
    ArtifactNomination, EvidenceVerifyHost, FileNomination, ReferenceNominations,
    SnapshotCodecError, VerifiedArtifactResult, VerifiedEvidenceSnapshot, VerifiedFileResult,
    MAX_EVIDENCE_BYTES, MAX_EVIDENCE_ITEMS, MAX_EVIDENCE_SNAPSHOT_BYTES, MAX_ITEM_EXCERPT_BYTES,
};
use grapt_provider::CodexInputItem;
use grapt_sandbox::plan::PrivatePaths;
use grapt_session::inbox::InboxGateway;
use grapt_store::artifact::{
    ArtifactKind, ArtifactStore, CaptureBound, CaptureError, FilesystemArtifactStore, Sensitivity,
};
use grapt_types::{ArtifactId, ArtifactRef, SessionId, ToolCallId};

use crate::permission_preset::ResolvedPolicy;
use crate::tools::paths::{
    path_text, profile_path, resolve_existing_typed, validate_spelling, ResolveError,
};
use crate::tools::sandbox::workspace_private_paths;

/// Bounded read limit for live workspace files during compaction rehydration.
const MAX_LIVE_FILE_READ_BYTES: u64 = 256 * 1024;

#[derive(Debug, thiserror::Error)]
pub(crate) enum EvidenceCaptureError {
    #[error("verified evidence snapshot encode failed: {0}")]
    Encode(#[from] SnapshotCodecError),
    #[error("verified evidence capture bound invalid")]
    InvalidBound,
    #[error("{0}")]
    Capture(#[from] CaptureError),
    #[error("verified evidence snapshot capture was truncated")]
    Truncated,
}

/// Encode and capture a frozen verified-evidence snapshot into `artifacts`.
pub(crate) fn capture_evidence_snapshot(
    artifacts: &FilesystemArtifactStore,
    snapshot: &VerifiedEvidenceSnapshot,
) -> Result<(ArtifactRef, usize), EvidenceCaptureError> {
    let bytes = snapshot.rendered.len();
    let encoded = encode_snapshot(snapshot)?;
    let bound = CaptureBound::new(MAX_EVIDENCE_SNAPSHOT_BYTES, 4096)
        .ok_or(EvidenceCaptureError::InvalidBound)?;
    let captured = artifacts.capture(
        std::io::Cursor::new(encoded.as_bytes()),
        bound,
        ArtifactKind::CapturedOutput,
        Sensitivity::Ordinary,
    )?;
    if !captured.disposition().is_complete() {
        return Err(EvidenceCaptureError::Truncated);
    }
    Ok((captured.reference().clone(), bytes))
}

#[derive(Clone)]
pub(crate) struct ProductEvidenceHost {
    workspace_root: PathBuf,
    service_root: PathBuf,
    policy: ResolvedPolicy,
    gateway: Arc<InboxGateway>,
    artifacts: Arc<FilesystemArtifactStore>,
    session: SessionId,
    private: Arc<OnceLock<Option<PrivatePaths>>>,
}

impl std::fmt::Debug for ProductEvidenceHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProductEvidenceHost")
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl ProductEvidenceHost {
    pub(crate) fn new(
        workspace_root: PathBuf,
        service_root: PathBuf,
        policy: ResolvedPolicy,
        gateway: Arc<InboxGateway>,
        artifacts: Arc<FilesystemArtifactStore>,
        session: SessionId,
    ) -> Self {
        Self {
            workspace_root,
            service_root,
            policy,
            gateway,
            artifacts,
            session,
            private: Arc::new(OnceLock::new()),
        }
    }

    /// Run file and artifact verification on a blocking thread so async worker
    /// threads stay unblocked and stacks stay bounded.
    pub(crate) async fn verify_snapshot(
        self,
        nominations: ReferenceNominations,
        existing: Vec<CodexInputItem>,
    ) -> Option<VerifiedEvidenceSnapshot> {
        if nominations.is_empty() {
            return None;
        }
        tokio::task::spawn_blocking(move || {
            let refs: Vec<&CodexInputItem> = existing.iter().collect();
            build_verified_evidence_snapshot(
                &nominations,
                &self,
                &refs,
                MAX_EVIDENCE_ITEMS,
                MAX_EVIDENCE_BYTES,
            )
        })
        .await
        .ok()
        .flatten()
    }

    fn private_paths(&self) -> Option<&PrivatePaths> {
        self.private
            .get_or_init(|| workspace_private_paths(&self.workspace_root, &self.service_root).ok())
            .as_ref()
    }

    fn read_permitted(&self, candidate: &Path) -> bool {
        if self.policy.withholds("read") {
            return false;
        }
        let resource = path_text(candidate);
        self.policy.allows_action("read", &resource)
    }
}

impl EvidenceVerifyHost for ProductEvidenceHost {
    fn verify_file(&self, nomination: &FileNomination) -> Option<VerifiedFileResult> {
        let requested_str = nomination.path.trim();
        if requested_str.is_empty() || requested_str.len() > 512 || requested_str.contains('\0') {
            return None;
        }
        let requested = Path::new(requested_str);
        validate_spelling(requested).ok()?;
        if requested
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return None;
        }
        if profile_path(requested) || is_secret_file_path(requested) {
            return None;
        }
        let private = self.private_paths()?;
        if requested.is_absolute()
            && grapt_extensions::authority_path::relative_checked(&self.workspace_root, requested)
                .is_err()
        {
            return None;
        }
        let lexical_target = if requested.is_absolute() {
            requested.to_path_buf()
        } else {
            self.workspace_root.join(requested)
        };
        if private.classify_requested(&lexical_target).ok()?.is_some() {
            return None;
        }
        if !self.read_permitted(&lexical_target) {
            return None;
        }

        let target = match resolve_existing_typed(&self.workspace_root, requested_str, false) {
            Ok(target) => target,
            Err(ResolveError::Canonicalize { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                // Never disclose dangling symlink targets.
                if let Ok(meta) = std::fs::symlink_metadata(&lexical_target) {
                    if grapt_tools::local::is_link(&meta) {
                        return None;
                    }
                }
                let display = normalized_display_path(&self.workspace_root, &lexical_target)?;
                return Some(VerifiedFileResult::Stale {
                    path: display,
                    sha256: None,
                    symbol: nomination.symbol.clone(),
                    reason: nomination.reason.clone(),
                    detail: "file missing or deleted on disk".to_owned(),
                });
            }
            Err(_) => return None,
        };

        // Re-check every security invariant on the canonicalized target.
        if private.classify(&target).is_some()
            || profile_path(&target)
            || is_secret_file_path(&target)
            || !self.read_permitted(&target)
        {
            return None;
        }
        let bytes =
            grapt_tools::local::read_below(&self.workspace_root, &target, MAX_LIVE_FILE_READ_BYTES)
                .ok()?;
        if bytes.contains(&0) {
            return None;
        }
        let content = std::str::from_utf8(&bytes).ok()?;
        let display = normalized_display_path(&self.workspace_root, &target)?;
        Some(extract_verified_file_excerpt(&display, content, nomination))
    }

    fn verify_artifact(&self, nomination: &ArtifactNomination) -> Option<VerifiedArtifactResult> {
        let call = nomination.call_id.as_deref().and_then(ToolCallId::new);
        let artifact = nomination.artifact_id.as_deref().and_then(ArtifactId::new);
        if call.is_none() && artifact.is_none() {
            return None;
        }
        let snapshots = self.gateway.snapshot_source().ok()?;
        let artifacts = Arc::clone(&self.artifacts);
        let session = self.session.clone();
        let resolved = snapshots
            .project(move |inbox| {
                Ok::<_, std::convert::Infallible>(
                    super::history_tool::resolve_session_artifact_excerpt(
                        inbox.store(),
                        &artifacts,
                        &session,
                        call.as_ref(),
                        artifact.as_ref(),
                        MAX_ITEM_EXCERPT_BYTES,
                    ),
                )
            })
            .ok()?
            .ok()??;
        Some(VerifiedArtifactResult {
            call_id: resolved.0.as_str().to_owned(),
            artifact_id: resolved.1.map(|id| id.as_str().to_owned()),
            reason: nomination.reason.clone(),
            excerpt: resolved.2,
        })
    }
}

fn normalized_display_path(workspace_root: &Path, target: &Path) -> Option<String> {
    let relative =
        grapt_extensions::authority_path::relative_checked(workspace_root, target).ok()?;
    let parts: Vec<&str> = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// Conservative secret-file exclusion aligned with credential/profile hygiene.
fn is_secret_file_path(path: &Path) -> bool {
    for component in path.components() {
        if let Component::Normal(name) = component {
            if let Some(text) = name.to_str() {
                let lower = text.to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    ".git" | ".grapt" | ".secode" | ".ssh" | ".aws" | ".gnupg" | ".kube"
                ) {
                    return true;
                }
            }
        }
    }
    let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let lower = file_name.to_ascii_lowercase();
    if lower == ".env"
        || (lower.starts_with(".env.")
            && !matches!(
                lower.as_str(),
                ".env.example" | ".env.sample" | ".env.template"
            ))
        || lower.ends_with(".env")
    {
        return true;
    }
    if [
        ".pem",
        ".key",
        ".p12",
        ".pfx",
        ".jks",
        ".keystore",
        ".credential",
        ".credentials",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
    {
        return true;
    }
    matches!(
        lower.as_str(),
        "id_rsa"
            | "id_ed25519"
            | "id_ecdsa"
            | "id_dsa"
            | "credentials.json"
            | "secrets.json"
            | "secrets.yaml"
            | "secrets.yml"
            | "secrets.toml"
            | ".npmrc"
            | ".pypirc"
            | ".netrc"
            | ".git-credentials"
            | ".htpasswd"
            | "service.conf"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_engine::continuation::evidence_rehydration::{EvidenceStatus, NominationOrigin};
    use grapt_permission::preset::{Preset, ShellContainment};
    use grapt_store::EventStore;

    fn test_host(
        workspace: &Path,
        service: &Path,
        home: &Path,
        policy: ResolvedPolicy,
    ) -> Result<
        (
            ProductEvidenceHost,
            crate::application::test_gateway::TestGateway,
        ),
        Box<dyn std::error::Error>,
    > {
        let store = EventStore::open_in_memory()?;
        grapt_session::inbox::Inbox::ensure_tables(store.connection())?;
        let fixture = crate::application::test_gateway::TestGateway::start(store)?;
        let artifacts = Arc::new(FilesystemArtifactStore::open(
            service.join("artifacts"),
            b"evidence-host-test-key".to_vec(),
            Box::new(grapt_store::SystemClock),
        )?);
        let session: SessionId = "ses_evidence_host_unit".parse()?;
        let private = PrivatePaths::resolve(service, home)?.for_workspace(workspace);
        let host = ProductEvidenceHost {
            workspace_root: std::fs::canonicalize(workspace)?,
            service_root: service.to_path_buf(),
            policy,
            gateway: Arc::new(fixture.gateway()),
            artifacts,
            session,
            private: Arc::new(OnceLock::from(Some(private))),
        };
        Ok((host, fixture))
    }

    #[test]
    fn verifies_valid_file_and_relocates_moved_symbol() -> Result<(), Box<dyn std::error::Error>> {
        let scratch = tempfile::tempdir()?;
        let root = std::fs::canonicalize(scratch.path())?;
        let (workspace, service, home) = (root.join("work"), root.join("svc"), root.join("home"));
        for dir in [&workspace, &service, &home] {
            std::fs::create_dir_all(dir)?;
        }
        let mut lines: Vec<String> = (1..=35).map(|i| format!("// line {i}")).collect();
        lines[27] = "pub fn compute_delta(x: i32) -> i32 { x + 7 }".to_owned();
        std::fs::create_dir_all(workspace.join("src"))?;
        std::fs::write(workspace.join("src/math.rs"), lines.join("\n"))?;

        let policy = ResolvedPolicy::for_test(
            Preset::Maintainer,
            grapt_types::SessionMode::Implement,
            ShellContainment::Contained,
        );
        let (host, _gw) = test_host(&workspace, &service, &home, policy)?;
        let res = host
            .verify_file(&FileNomination {
                path: "src/math.rs".to_owned(),
                start_line: Some(1),
                end_line: Some(5),
                symbol: Some("compute_delta".to_owned()),
                reason: Some("active edit".to_owned()),
                origin: NominationOrigin::Model,
            })
            .ok_or("expected verified file")?;
        let VerifiedFileResult::Excerpt {
            path,
            start_line,
            relocated,
            numbered_excerpt,
            sha256,
            ..
        } = res
        else {
            return Err("expected Excerpt".into());
        };
        assert_eq!(path, "src/math.rs");
        assert_eq!(start_line, 28);
        assert!(relocated);
        assert_eq!(sha256.len(), 64);
        assert!(numbered_excerpt.contains("28: pub fn compute_delta"));
        Ok(())
    }

    #[test]
    fn silently_drops_secret_outside_traversal_and_denied_files(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let scratch = tempfile::tempdir()?;
        let root = std::fs::canonicalize(scratch.path())?;
        let (workspace, service, home) = (root.join("work"), root.join("svc"), root.join("home"));
        for dir in [&workspace, &service, &home, &home.join(".ssh")] {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(workspace.join(".env"), "API_KEY=supersecret")?;
        std::fs::write(workspace.join("private.pem"), "PRIVATE KEY")?;
        std::fs::write(root.join("outside.txt"), "OUTSIDE_SECRET")?;
        std::fs::write(home.join(".ssh/id_rsa"), "SSH_PRIVATE_KEY")?;
        std::fs::write(workspace.join("allowed.rs"), "pub fn ok() {}\n")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("outside.txt"), workspace.join("escape.txt"))?;

        let policy = ResolvedPolicy::for_test(
            Preset::Maintainer,
            grapt_types::SessionMode::Implement,
            ShellContainment::Contained,
        );
        let (host, _gw) = test_host(&workspace, &service, &home, policy)?;

        for forbidden in [
            ".env",
            "private.pem",
            "../outside.txt",
            &root.join("outside.txt").to_string_lossy(),
            &home.join(".ssh/id_rsa").to_string_lossy(),
            "escape.txt",
        ] {
            let nom = FileNomination {
                path: forbidden.to_owned(),
                start_line: Some(1),
                end_line: Some(10),
                symbol: None,
                reason: None,
                origin: NominationOrigin::Model,
            };
            assert!(
                host.verify_file(&nom).is_none(),
                "forbidden path {forbidden} was not dropped"
            );
        }

        // Missing ordinary workspace file reports StaleMissing honestly.
        let missing = host.verify_file(&FileNomination {
            path: "deleted.rs".to_owned(),
            start_line: Some(1),
            end_line: Some(5),
            symbol: None,
            reason: None,
            origin: NominationOrigin::Model,
        });
        assert!(matches!(missing, Some(VerifiedFileResult::Stale { .. })));

        // Non-existent secret path MUST still return None (never leak existence).
        assert!(host
            .verify_file(&FileNomination {
                path: "nonexistent.env".to_owned(),
                start_line: None,
                end_line: None,
                symbol: None,
                reason: None,
                origin: NominationOrigin::Model,
            })
            .is_none());

        // Allowed workspace file passes cleanly.
        let snapshot = build_verified_evidence_snapshot(
            &ReferenceNominations {
                files: vec![FileNomination {
                    path: "allowed.rs".to_owned(),
                    start_line: Some(1),
                    end_line: Some(5),
                    symbol: None,
                    reason: None,
                    origin: NominationOrigin::Model,
                }],
                artifacts: Vec::new(),
            },
            &host,
            &[],
            MAX_EVIDENCE_ITEMS,
            MAX_EVIDENCE_BYTES,
        )
        .ok_or("expected allowed snapshot")?;
        assert_eq!(snapshot.items.len(), 1);
        assert_eq!(snapshot.items[0].status, EvidenceStatus::Verified);
        assert!(snapshot.rendered.contains("pub fn ok()"));
        Ok(())
    }
}
