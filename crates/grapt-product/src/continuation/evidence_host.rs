//! Grapt-verified rehydration host enforcing workspace containment, read
//! permissions, hook gates, secret-file exclusions, session-owned artifact
//! lookup, and bounded on-disk SHA-256 freshness / symbol re-resolution.

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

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
/// Upper bound on host verification time during compaction before dropping optional evidence.
const VERIFY_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(5);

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

/// Encode and capture a frozen verified-evidence snapshot into `artifacts` as
/// `SecretBearing` (since excerpts may derive from `SecretBearing` tool outputs).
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
        Sensitivity::SecretBearing,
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
    file_rehydration_blocked_by_hooks: bool,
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
        file_rehydration_blocked_by_hooks: bool,
        gateway: Arc<InboxGateway>,
        artifacts: Arc<FilesystemArtifactStore>,
        session: SessionId,
    ) -> Self {
        Self {
            workspace_root,
            service_root,
            policy,
            file_rehydration_blocked_by_hooks,
            gateway,
            artifacts,
            session,
            private: Arc::new(OnceLock::new()),
        }
    }

    /// Run file and artifact verification on a blocking thread with a short
    /// timeout so async worker threads stay unblocked and stacks stay bounded.
    pub(crate) async fn verify_snapshot(
        self,
        nominations: ReferenceNominations,
        existing: Vec<CodexInputItem>,
    ) -> Option<VerifiedEvidenceSnapshot> {
        if nominations.is_empty() {
            return None;
        }
        let session = self.session.clone();
        let handle = tokio::task::spawn_blocking(move || {
            let refs: Vec<&CodexInputItem> = existing.iter().collect();
            build_verified_evidence_snapshot(
                &nominations,
                &self,
                &refs,
                MAX_EVIDENCE_ITEMS,
                MAX_EVIDENCE_BYTES,
            )
        });
        match tokio::time::timeout(VERIFY_SNAPSHOT_TIMEOUT, handle).await {
            Ok(Ok(snapshot)) => snapshot,
            Ok(Err(error)) => {
                crate::diagnostics::report(format!(
                    "session {session}: optional evidence verification task failed: {error}"
                ));
                None
            }
            Err(_) => {
                crate::diagnostics::report(format!(
                    "session {session}: optional evidence verification timed out after {}s",
                    VERIFY_SNAPSHOT_TIMEOUT.as_secs()
                ));
                None
            }
        }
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
        if self.file_rehydration_blocked_by_hooks {
            return None;
        }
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
                let relative = grapt_extensions::authority_path::relative_checked(
                    &self.workspace_root,
                    &lexical_target,
                )
                .ok()?;
                // Walk EVERY existing ancestor below workspace_root so an
                // intermediate symlink (e.g. `link -> /outside`) never acts as
                // a missing-vs-existing existence oracle.
                if has_symlink_ancestor_below(&self.workspace_root, relative) {
                    return None;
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

/// True if any existing component prefix of `relative` below `root` is a
/// symlink (or unreadable for any reason other than `NotFound`), failing closed.
fn has_symlink_ancestor_below(root: &Path, relative: &Path) -> bool {
    let mut current = root.to_path_buf();
    for component in relative.components() {
        match component {
            Component::CurDir => continue,
            Component::Normal(name) => current.push(name),
            _ => return true,
        }
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if grapt_tools::local::is_link(&meta) => return true,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(_) => return true,
        }
    }
    false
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
        blocked_by_hooks: bool,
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
            file_rehydration_blocked_by_hooks: blocked_by_hooks,
            gateway: Arc::new(fixture.gateway()),
            artifacts,
            session,
            private: Arc::new(OnceLock::from(Some(private))),
        };
        Ok((host, fixture))
    }

    #[test]
    fn verifies_file_relocation_and_secret_exclusions() -> Result<(), Box<dyn std::error::Error>> {
        let scratch = tempfile::tempdir()?;
        let root = std::fs::canonicalize(scratch.path())?;
        let (workspace, service, home, outside) = (
            root.join("work"),
            root.join("svc"),
            root.join("home"),
            root.join("outside_dir"),
        );
        for dir in [&workspace, &service, &home, &home.join(".ssh"), &outside] {
            std::fs::create_dir_all(dir)?;
        }
        let mut lines: Vec<String> = (1..=35).map(|i| format!("// line {i}")).collect();
        lines[27] = "pub fn compute_delta(x: i32) -> i32 { x + 7 }".to_owned();
        std::fs::create_dir_all(workspace.join("src"))?;
        std::fs::write(workspace.join("src/math.rs"), lines.join("\n"))?;
        std::fs::write(workspace.join(".env"), "API_KEY=supersecret")?;
        std::fs::write(workspace.join("private.pem"), "PRIVATE KEY")?;
        std::fs::write(outside.join("existing.txt"), "OUTSIDE_SECRET")?;
        std::fs::write(home.join(".ssh/id_rsa"), "SSH_PRIVATE_KEY")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, workspace.join("link_out"))?;

        let policy = ResolvedPolicy::for_test(
            Preset::Maintainer,
            grapt_types::SessionMode::Implement,
            ShellContainment::Contained,
        );
        let (host, _gw) = test_host(&workspace, &service, &home, policy, false)?;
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
        assert!(matches!(
            res,
            VerifiedFileResult::Excerpt {
                start_line: 28,
                relocated: true,
                ..
            }
        ));
        // Intermediate symlink directory: both existing AND nonexistent return None (no oracle).
        for forbidden in [
            ".env",
            "private.pem",
            "nonexistent.env",
            "../outside_dir/existing.txt",
            &outside.join("existing.txt").to_string_lossy(),
            &home.join(".ssh/id_rsa").to_string_lossy(),
            "link_out/existing.txt",
            "link_out/nonexistent.txt",
        ] {
            assert!(
                host.verify_file(&FileNomination {
                    path: forbidden.to_owned(),
                    start_line: Some(1),
                    end_line: Some(5),
                    symbol: None,
                    reason: None,
                    origin: NominationOrigin::Model,
                })
                .is_none(),
                "forbidden path {forbidden} was not dropped"
            );
        }
        assert!(matches!(
            host.verify_file(&FileNomination {
                path: "src/deleted.rs".to_owned(),
                start_line: Some(1),
                end_line: Some(5),
                symbol: None,
                reason: None,
                origin: NominationOrigin::Model,
            }),
            Some(VerifiedFileResult::Stale { .. })
        ));
        Ok(())
    }

    #[test]
    fn enforces_hook_gate_and_secret_bearing_capture_bounds(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let scratch = tempfile::tempdir()?;
        let root = std::fs::canonicalize(scratch.path())?;
        let (workspace, service, home) = (root.join("work"), root.join("svc"), root.join("home"));
        for dir in [&workspace, &service, &home] {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(workspace.join("lib.rs"), "pub fn ok() {}\n")?;
        let load_hook_gate = |cfg: &str| -> Result<bool, Box<dyn std::error::Error>> {
            std::fs::write(service.join("grapt.jsonc"), cfg)?;
            Ok(crate::hooks::HookRuntime::load(&workspace, &service, &[])?.gates_tool_read())
        };
        assert!(!load_hook_gate(
            r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"true"}]}]}}"#,
        )?);
        assert!(load_hook_gate(
            r#"{"hooks":{"PreToolUse":[{"matcher":"*","hooks":[{"type":"command","command":"true"}]}]}}"#,
        )?);
        assert!(load_hook_gate(
            r#"{"hooks":{"PermissionRequest":[{"matcher":"Read","hooks":[{"type":"command","command":"true"}]}]}}"#,
        )?);
        let pre_read_blocks = load_hook_gate(
            r#"{"hooks":{"PreToolUse":[{"matcher":"Read","hooks":[{"type":"command","command":"true"}]}]}}"#,
        )?;
        assert!(pre_read_blocks);
        let policy = ResolvedPolicy::for_test(
            Preset::Maintainer,
            grapt_types::SessionMode::Implement,
            ShellContainment::Contained,
        );
        let (gated, _gw1) =
            test_host(&workspace, &service, &home, policy.clone(), pre_read_blocks)?;
        let nom = FileNomination {
            path: "lib.rs".to_owned(),
            start_line: Some(1),
            end_line: Some(2),
            symbol: Some("ok".to_owned()),
            reason: None,
            origin: NominationOrigin::Model,
        };
        assert!(gated.verify_file(&nom).is_none());

        let (host, _gw2) = test_host(&workspace, &service, &home, policy, false)?;
        let snap = build_verified_evidence_snapshot(
            &ReferenceNominations {
                files: vec![nom],
                artifacts: Vec::new(),
            },
            &host,
            &[],
            MAX_EVIDENCE_ITEMS,
            MAX_EVIDENCE_BYTES,
        )
        .ok_or("expected snapshot")?;
        assert_eq!(snap.items[0].status, EvidenceStatus::Verified);
        let (art_ref, _) = capture_evidence_snapshot(&host.artifacts, &snap)?;
        assert!(!art_ref.id().as_str().is_empty());
        let huge = VerifiedEvidenceSnapshot {
            version: 1,
            rendered: "x".repeat(20_000),
            items: Vec::new(),
        };
        assert!(matches!(
            capture_evidence_snapshot(&host.artifacts, &huge),
            Err(EvidenceCaptureError::Encode(_))
        ));
        Ok(())
    }

    #[test]
    fn plugin_tool_hooks_gate_file_rehydration() {
        let mk_reg = |domain: &str, name: &str| {
            vec![grapt_plugin::PluginRegistration {
                plugin_id: "p1".to_owned(),
                tools: Vec::new(),
                callbacks: vec![grapt_plugin::PluginCallback {
                    domain: domain.to_owned(),
                    name: name.to_owned(),
                    callback: 1,
                }],
                capabilities: Vec::new(),
            }]
        };
        assert!(
            crate::plugin_runtime::PluginRuntime::registrations_gate_tool_read(&mk_reg(
                "tool",
                "hook.execute.before"
            ),)
        );
        assert!(
            crate::plugin_runtime::PluginRuntime::registrations_gate_tool_read(&mk_reg(
                "tool",
                "hook.execute.after"
            ),)
        );
        assert!(
            !crate::plugin_runtime::PluginRuntime::registrations_gate_tool_read(&mk_reg(
                "context", "prepare"
            ),)
        );
    }

    #[tokio::test]
    async fn verify_artifact_enforces_session_and_history_visibility_ownership(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use super::super::test_support::promote_test_input;
        use super::super::tests::shell_preview::{commit_session_shell_call, create_real_session};
        use super::super::tests::{CountingIds, FixedClock, Fixture};
        use std::sync::atomic::AtomicU64;

        let fixture = Fixture::new("ev-art-own")?;
        let ids = Arc::new(CountingIds(AtomicU64::new(97_000)));
        let own = create_real_session(&fixture, &ids, "ev_own")?;
        let foreign = create_real_session(&fixture, &ids, "ev_foreign")?;
        let (own_in, foreign_in): (grapt_types::MessageId, grapt_types::MessageId) =
            ("msg_ev_own_in".parse()?, "msg_ev_foreign_in".parse()?);
        promote_test_input(fixture.inbox()?, &own, &own_in, "own")?;
        promote_test_input(fixture.inbox()?, &foreign, &foreign_in, "foreign")?;
        let own_art =
            commit_session_shell_call(&fixture, &own, 1, "call_ev_own", b"OWN_ARTIFACT_BODY")
                .await?;
        let foreign_art = commit_session_shell_call(
            &fixture,
            &foreign,
            2,
            "call_ev_foreign",
            b"FOREIGN_SECRET_BODY",
        )
        .await?;
        let scratch = tempfile::tempdir()?;
        let root = std::fs::canonicalize(scratch.path())?;
        let host = ProductEvidenceHost {
            workspace_root: root.clone(),
            service_root: fixture.artifact_root.clone(),
            policy: ResolvedPolicy::for_test(
                Preset::Maintainer,
                grapt_types::SessionMode::Implement,
                ShellContainment::Contained,
            ),
            file_rehydration_blocked_by_hooks: false,
            gateway: Arc::new(fixture.inbox()?.clone()),
            artifacts: Arc::clone(fixture.artifacts()?),
            session: own.clone(),
            private: Arc::new(OnceLock::from(Some(
                PrivatePaths::resolve(&fixture.artifact_root, &root)?.for_workspace(&root),
            ))),
        };
        let lookup = |call: Option<&str>, art: Option<&str>| {
            host.verify_artifact(&ArtifactNomination {
                call_id: call.map(str::to_owned),
                artifact_id: art.map(str::to_owned),
                reason: None,
            })
        };
        assert!(lookup(Some("call_ev_own"), None)
            .ok_or("own call")?
            .excerpt
            .contains("OWN_ARTIFACT_BODY"));
        assert!(lookup(None, Some(own_art.as_str()))
            .ok_or("own art")?
            .excerpt
            .contains("OWN_ARTIFACT_BODY"));
        for (call, art) in [
            (Some("call_ev_foreign"), None),
            (None, Some(foreign_art.as_str())),
            (None, Some("f".repeat(64).as_str())),
        ] {
            assert!(lookup(call, art).is_none());
        }
        fixture.on_writer(move |inbox| {
            let auth = grapt_types::DeterministicAuthorities::new(&FixedClock, &*ids);
            let sel = grapt_session::rewind::select(inbox.store(), &own, &own_in)
                .map_err(|e| e.to_string())?;
            grapt_session::rewind::commit(
                inbox.store_mut(),
                &auth,
                &sel,
                &mut [&mut grapt_session::inbox::InboxProjector],
            )
            .map_err(|e| e.to_string())
        })??;
        assert!(lookup(Some("call_ev_own"), Some(own_art.as_str())).is_none());
        Ok(())
    }
}
