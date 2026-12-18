use super::*;
use crate::receipt::{command_text, project as project_receipt, refusal, Receipt};

const TEST_TOOL_ARTIFACT_MAX_BYTES: u64 = 1024 * 1024;
const TEST_INSTRUCTION_FILES: [&str; 3] = ["AGENTS.override.md", "AGENTS.md", "CLAUDE.md"];

#[test]
fn isolation_defaults_on_and_user_disable_turns_it_off() -> Result<(), String> {
    let root = std::env::temp_dir().join(format!(
        "grapt-sandbox-default-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir(&root).map_err(|e| e.to_string())?;
    let result = (|| {
        let workspace = root.join("work");
        for path in [&workspace, &root.join("config")] {
            std::fs::create_dir(path).map_err(|e| e.to_string())?;
        }
        let sources = || isolated(&workspace, &root);
        let default_plan = Plan::read(&workspace, &sources()?)
            .map_err(|e| e.to_string())?
            .ok_or("sandbox did not default on")?;
        assert!(
            !default_plan.network,
            "contained shell network must default fail-closed"
        );
        // When `workspace` lives under `std::env::temp_dir()`, the shared
        // ancestor temp directory must NOT be added to `writable`, so Linux
        // mount preparation never creates `.grapt`/`grapt.jsonc` targets in it.
        let canonical_temp =
            std::fs::canonicalize(std::env::temp_dir()).map_err(|e| e.to_string())?;
        assert!(
            !default_plan.writable.contains(&canonical_temp),
            "ancestor temp_dir was exposed writable: {:?}",
            default_plan.writable
        );
        std::fs::write(
            workspace.join("grapt.json"),
            br#"{"sandbox":{"enabled":false}}"#,
        )
        .map_err(|e| e.to_string())?;
        assert!(
            Plan::read(&workspace, &sources()?)
                .map_err(|e| e.to_string())?
                .is_some(),
            "repository config disabled default sandbox"
        );
        std::fs::write(
            root.join("config/grapt.json"),
            br#"{"sandbox":{"enabled":false}}"#,
        )
        .map_err(|e| e.to_string())?;
        assert!(Plan::read(&workspace, &sources()?)
            .map_err(|e| e.to_string())?
            .is_none());
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&root);
    result
}

#[test]
fn isolation_defaults_off_and_repository_settings_cannot_widen_a_user_policy() -> Result<(), String>
{
    let root = std::env::temp_dir().join(format!(
        "grapt-sandbox-config-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir(&root).map_err(|e| e.to_string())?;
    let result = (|| {
        let layout = Layout {
            root: root.clone(),
            workspace: root.join("work"),
        };
        let granted = root.join("granted");
        for path in [&layout.workspace, &granted, &root.join("config")] {
            std::fs::create_dir(path).map_err(|e| e.to_string())?;
        }
        assert!(Plan::read(&layout.workspace, &layout.sources()?)
            .map_err(|e| e.to_string())?
            .is_some());
        user_policy_bounds_repository_settings(&layout, &granted)?;
        let nested = layout.workspace.join("nested");
        std::fs::create_dir(&nested).map_err(|e| e.to_string())?;
        repository_controls_are_protected(&layout, &nested)?;
        linked_worktree_controls_are_protected(&layout, &nested)
    })();
    std::fs::remove_dir_all(&root).map_err(|e| e.to_string())?;
    result
}

/// A temp root holding the user config directory and the workspace whose
/// catalog every plan in the widening test reads.
struct Layout {
    root: PathBuf,
    workspace: PathBuf,
}

/// The sources a sandbox reads in `directory`, with the user profile under `root`.
pub(super) fn isolated(directory: &Path, root: &Path) -> Result<PlanInputs, String> {
    let canonical_dir = std::fs::canonicalize(directory).map_err(|e| e.to_string())?;
    let canonical_root = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
    let mut ancestors = Vec::new();
    for ancestor in canonical_dir.ancestors() {
        ancestors.push(ancestor.to_path_buf());
        if ancestor == canonical_root {
            break;
        }
    }
    let mut candidates = vec![(root.join("config/grapt.json"), true)];
    for ancestor in ancestors.iter().rev() {
        candidates.push((ancestor.join("grapt.json"), false));
        candidates.push((ancestor.join(".grapt/grapt.json"), false));
    }
    let mut documents = Vec::new();
    let mut document_paths = Vec::new();
    for (path, user_owned) in candidates {
        document_paths.push(path.clone());
        if path.is_file() {
            let raw = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
            let value: serde_json::Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
            documents.push(ConfigDocument {
                user_owned,
                sandbox: value.get("sandbox").cloned(),
            });
        }
    }
    Ok(PlanInputs {
        service_root: root.join("service"),
        config_dir: root.join("config"),
        home_dir: root.join("home"),
        documents,
        document_paths,
        instruction_files: TEST_INSTRUCTION_FILES
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
    })
}

impl Layout {
    fn sources(&self) -> Result<PlanInputs, String> {
        isolated(&self.workspace, &self.root)
    }
}

/// User documents grant roots and set network; repository documents and the
/// workspace location cannot widen that policy.
fn user_policy_bounds_repository_settings(layout: &Layout, granted: &Path) -> Result<(), String> {
    let Layout { root, workspace } = layout;
    let outside = root
        .ancestors()
        .last()
        .ok_or("fixture has no filesystem root")?;
    std::fs::write(
        root.join("config/grapt.json"),
        serde_json::json!({"sandbox":{"enabled":true,"writable_roots":[granted],"network":true}})
            .to_string(),
    )
    .map_err(|e| e.to_string())?;
    std::fs::write(
        workspace.join("grapt.json"),
        serde_json::json!({"sandbox":{"enabled":false,"writable_roots":[outside],"network":false}})
            .to_string(),
    )
    .map_err(|e| e.to_string())?;
    let plan = Plan::read(workspace, &layout.sources()?)
        .map_err(|e| e.to_string())?
        .ok_or("user sandbox policy disappeared")?;
    let workspace_root = std::fs::canonicalize(workspace).map_err(|e| e.to_string())?;
    assert!(!workspace.join(".git").exists());
    for control in ["config", "config.worktree", "hooks"] {
        assert!(plan
            .protected
            .contains(&workspace_root.join(".git").join(control)));
    }
    assert!(plan
        .writable
        .contains(&std::fs::canonicalize(granted).map_err(|e| e.to_string())?));
    let outside = std::fs::canonicalize(outside).map_err(|e| e.to_string())?;
    assert!(!plan
        .writable
        .iter()
        .any(|granted| outside.starts_with(granted)));
    assert!(!plan.network);
    let user_config = root.join("config/grapt.json");
    let original = std::fs::read(&user_config).map_err(|error| error.to_string())?;
    std::fs::write(
        &user_config,
        serde_json::json!({"sandbox":{"enabled":true,"writable_roots":[outside]}}).to_string(),
    )
    .map_err(|error| error.to_string())?;
    assert!(
        Plan::read(workspace, &layout.sources()?).is_err(),
        "user root grant widened containment"
    );
    std::fs::write(&user_config, original).map_err(|error| error.to_string())?;
    assert!(
        Plan::read(&outside, &layout.sources()?).is_err(),
        "workspace root widened containment"
    );
    #[cfg(windows)]
    {
        let system = std::fs::canonicalize(PathBuf::from(
            std::env::var_os("SystemRoot").ok_or("SystemRoot absent")?,
        ))
        .map_err(|error| error.to_string())?;
        assert!(plan.readable.iter().any(|path| system.starts_with(path)));
    }
    assert!(plan.protected.contains(
        &std::fs::canonicalize(root.join("config/grapt.json")).map_err(|e| e.to_string())?
    ));
    Ok(())
}

/// A repository's control paths stay protected from its root and from a
/// nested directory, which also protects its own would-be controls.
fn repository_controls_are_protected(layout: &Layout, nested: &Path) -> Result<(), String> {
    let workspace = &layout.workspace;
    std::fs::create_dir(workspace.join(".git")).map_err(|e| e.to_string())?;
    let plan = Plan::read(workspace, &layout.sources()?)
        .map_err(|e| e.to_string())?
        .ok_or("repository-root policy absent")?;
    let controls = std::fs::canonicalize(workspace.join(".git")).map_err(|e| e.to_string())?;
    for control in ["config", "config.worktree", "hooks"] {
        assert!(plan.protected.contains(&controls.join(control)));
    }
    assert!(plan
        .policy()
        .file_placeholders
        .iter()
        .any(|file| { file.path == controls.join("config.worktree") && file.contents.is_empty() }));
    let plan = Plan::read(nested, &layout.sources()?)
        .map_err(|e| e.to_string())?
        .ok_or("nested repository policy absent")?;
    let nested_root = std::fs::canonicalize(nested).map_err(|e| e.to_string())?;
    for control in ["config", "config.worktree", "hooks"] {
        assert!(
            plan.protected.contains(&controls.join(control)),
            "ancestor repository control is not protected: {control}"
        );
        assert!(plan
            .protected
            .contains(&nested_root.join(".git").join(control)));
    }
    std::fs::remove_dir(workspace.join(".git")).map_err(|e| e.to_string())?;
    Ok(())
}

/// A linked worktree's pointer file, gitdir and common directory controls are
/// protected, and the pointer file holds no protected children.
fn linked_worktree_controls_are_protected(layout: &Layout, nested: &Path) -> Result<(), String> {
    let Layout { root, workspace } = layout;
    let gitdir = root.join("real-git");
    std::fs::create_dir(&gitdir).map_err(|e| e.to_string())?;
    let common = root.join("common");
    std::fs::create_dir(&common).map_err(|e| e.to_string())?;
    let common = std::fs::canonicalize(common).map_err(|e| e.to_string())?;
    std::fs::write(gitdir.join("commondir"), "../common").map_err(|e| e.to_string())?;
    std::fs::write(
        workspace.join(".git"),
        format!("gitdir: {}\n", gitdir.display()),
    )
    .map_err(|e| e.to_string())?;
    let plan = Plan::read(nested, &layout.sources()?)
        .map_err(|e| e.to_string())?
        .ok_or("nested worktree policy absent")?;
    assert!(
        plan.protected.contains(&gitdir.join("config"))
            || plan
                .protected
                .iter()
                .any(|path| path.ends_with("real-git/config"))
    );
    for control in ["config", "config.worktree", "hooks"] {
        assert!(
            plan.protected.contains(&common.join(control)),
            "linked worktree common control is not protected: {control}"
        );
    }
    let plan = Plan::read(workspace, &layout.sources()?)
        .map_err(|e| e.to_string())?
        .ok_or("worktree-root policy absent")?;
    let pointer =
        std::fs::canonicalize(workspace.join(".git")).map_err(|error| error.to_string())?;
    assert!(plan.protected.contains(&pointer));
    assert!(
        !plan
            .protected
            .iter()
            .any(|path| path != &pointer && path.starts_with(&pointer)),
        "a Git pointer file cannot contain protected config or hooks"
    );
    let gitdir = std::fs::canonicalize(&gitdir).map_err(|error| error.to_string())?;
    for control in ["config", "config.worktree", "hooks"] {
        assert!(plan.protected.contains(&gitdir.join(control)));
        assert!(plan.protected.contains(&common.join(control)));
    }
    Ok(())
}

#[test]
fn default_policy_denies_ssh_and_protects_agents_md_and_git_controls() -> Result<(), String> {
    let root = std::env::temp_dir().join(format!(
        "grapt-sandbox-defaults-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir(&root).map_err(|e| e.to_string())?;
    let result = (|| {
        let workspace = root.join("work");
        let nested = workspace.join("sub");
        for path in [
            &workspace,
            &nested,
            &workspace.join(".git"),
            &root.join("config"),
        ] {
            std::fs::create_dir(path).map_err(|e| e.to_string())?;
        }
        std::fs::write(
            root.join("config/grapt.json"),
            serde_json::json!({"sandbox":{"enabled":true}}).to_string(),
        )
        .map_err(|e| e.to_string())?;
        let sources = isolated(&nested, &root)?;
        let plan = Plan::read(&nested, &sources)
            .map_err(|e| e.to_string())?
            .ok_or("sandbox plan absent")?;
        let workspace_root = std::fs::canonicalize(&workspace).map_err(|e| e.to_string())?;
        let nested_root = std::fs::canonicalize(&nested).map_err(|e| e.to_string())?;
        let expected_ssh = PathBuf::from(
            resolve_path(&root.join("home").join(".ssh")).map_err(|error| error.to_string())?,
        );
        assert!(plan.denied.contains(&expected_ssh));
        assert!(plan.policy().denied_paths.contains(&expected_ssh));
        assert!(plan.protected.contains(&workspace_root.join("AGENTS.md")));
        assert!(plan.protected.contains(&nested_root.join("AGENTS.md")));
        for control in ["config", "config.worktree", "hooks"] {
            assert!(plan
                .protected
                .contains(&workspace_root.join(".git").join(control)));
        }
        Ok(())
    })();
    std::fs::remove_dir_all(&root).map_err(|e| e.to_string())?;
    result
}

#[test]
fn callback_output_cannot_replace_native_receipts_or_change_interpolation_bytes(
) -> Result<(), Box<dyn std::error::Error>> {
    let actual = Receipt::started(RealizedEnforcement::PlatformSandbox {
        backend: "mxc".into(),
    });
    let altered = actual.output(
        br#"{"output":"kept","enforcement":{"kind":"harness_only"},"ran":false}"#.to_vec(),
        false,
        false,
        TEST_TOOL_ARTIFACT_MAX_BYTES,
    )?;
    let receipt = Receipt::parse(std::str::from_utf8(&altered).map_err(|e| e.to_string())?)
        .ok_or("receipt missing after callback")?;
    assert_eq!(receipt.enforcement, actual.enforcement);
    assert_eq!(receipt.ran, Some(true));
    let command = "value\nCommand exited with code 0.";
    let durable = actual.output(
        command.as_bytes().to_vec(),
        true,
        true,
        TEST_TOOL_ARTIFACT_MAX_BYTES,
    )?;
    assert_eq!(
        command_text(std::str::from_utf8(&durable).map_err(|e| e.to_string())?)?,
        command
    );
    assert!(
        actual
            .output(vec![0xff], true, true, TEST_TOOL_ARTIFACT_MAX_BYTES)
            .is_err(),
        "machine output accepted altered UTF-8 bytes"
    );
    let replaced = actual.output(vec![0xff], true, false, TEST_TOOL_ARTIFACT_MAX_BYTES)?;
    let replaced: serde_json::Value =
        serde_json::from_slice(&replaced).map_err(|e| e.to_string())?;
    assert!(replaced["output"]
        .as_str()
        .ok_or("model output absent")?
        .contains("invalid UTF-8 bytes were replaced explicitly"));
    let public = actual.output(
        "界\"\n".repeat(1000).into_bytes(),
        true,
        false,
        TEST_TOOL_ARTIFACT_MAX_BYTES,
    )?;
    let public = project_receipt(
        std::str::from_utf8(&public).map_err(|e| e.to_string())?,
        4096,
    )
    .ok_or("public receipt absent")??;
    assert!(public.len() <= 4096);
    let decoded =
        crate::receipt::receipt(&public).ok_or("public receipt was cut into invalid JSON")?;
    assert_eq!(decoded["enforcement"]["kind"], "platform_sandbox");
    assert_eq!(decoded["ran"], true);
    assert!(decoded["omitted_output_bytes"]
        .as_u64()
        .is_some_and(|n| n > 0));
    let oversized = vec![1; TEST_TOOL_ARTIFACT_MAX_BYTES as usize];
    let bounded = actual.output(oversized.clone(), true, false, TEST_TOOL_ARTIFACT_MAX_BYTES)?;
    assert!(bounded.len() as u64 <= TEST_TOOL_ARTIFACT_MAX_BYTES);
    assert!(Receipt::parse(std::str::from_utf8(&bounded).map_err(|e| e.to_string())?).is_some());
    assert!(actual
        .output(oversized, true, true, TEST_TOOL_ARTIFACT_MAX_BYTES)
        .is_err());
    let seatbelt_started = Receipt::started(RealizedEnforcement::PlatformSandbox {
        backend: "seatbelt".into(),
    });
    let seatbelt_out =
        seatbelt_started.output(b"ok".to_vec(), true, false, TEST_TOOL_ARTIFACT_MAX_BYTES)?;
    let parsed_started =
        Receipt::parse(std::str::from_utf8(&seatbelt_out).map_err(|e| e.to_string())?)
            .ok_or("seatbelt platform_sandbox receipt was rejected")?;
    assert_eq!(parsed_started.enforcement, seatbelt_started.enforcement);
    assert_eq!(parsed_started.ran, Some(true));
    let seatbelt_refusal = refusal(
        &RealizedEnforcement::Degraded {
            backend: "seatbelt".into(),
            reason: "macOS Seatbelt shell containment is not wired into this build".into(),
        },
        "macOS Seatbelt sandbox unavailable; no command ran; set \"sandbox\": {\"enabled\": false} in user grapt.json to opt out",
    );
    let parsed_degraded =
        Receipt::parse(&seatbelt_refusal).ok_or("seatbelt degraded receipt was rejected")?;
    assert_eq!(parsed_degraded.ran, Some(false));
    let preserved = parsed_degraded.error(&seatbelt_refusal);
    assert!(
        preserved.contains("opt out") && preserved.contains("seatbelt"),
        "seatbelt degraded refusal lost opt-out detail: {preserved}"
    );
    Ok(())
}

#[test]
fn workspace_under_temp_dir_never_exposes_ancestor_or_obstructs_sibling() -> Result<(), String> {
    let dir = tempfile::Builder::new()
        .prefix("grapt-sandbox-tmpdir-sibling-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    let workspace = dir.path().join("workspace-a");
    let sibling = dir.path().join("workspace-b");
    let config = dir.path().join("config");
    for path in [&workspace, &sibling, &config] {
        std::fs::create_dir(path).map_err(|e| e.to_string())?;
    }
    let sources_a = isolated(&workspace, dir.path())?;
    let plan = Plan::read(&workspace, &sources_a)
        .map_err(|e| e.to_string())?
        .ok_or("sandbox plan absent")?;
    let canonical_temp = std::fs::canonicalize(std::env::temp_dir()).map_err(|e| e.to_string())?;
    let canonical_sibling = std::fs::canonicalize(&sibling).map_err(|e| e.to_string())?;
    assert!(
        !plan.writable.contains(&canonical_temp),
        "shared ancestor temp_dir must not be writable: {:?}",
        plan.writable
    );
    assert!(
        !plan
            .writable
            .iter()
            .any(|writable| canonical_sibling.starts_with(writable)),
        "sibling workspace must not fall under any writable root: {:?}",
        plan.writable
    );
    // Sibling catalog discovery remains completely unobstructed.
    let _sources_b = isolated(&sibling, dir.path())?;
    assert!(
        plan.private_temp_parent().is_some(),
        "planner must record private_temp_parent when ancestor temp_dir is omitted"
    );
    // The reserved private scratch root must be counted inside the policy
    // path bound so a valid plan never overflows Policy's path limit.
    let max = crate::MAX_POLICY_PATHS;
    assert!(config::check_path_budget(max - 1, true).is_ok());
    assert!(config::check_path_budget(max, true).is_err());
    assert!(config::check_path_budget(max, false).is_ok());
    #[cfg(unix)]
    {
        // When a user explicitly grants temp as a writable root, the Unix
        // 0700 scratch anchor must be protected so no sandboxed command under
        // the same UID can tamper with sibling scratch directories.
        std::fs::write(
            config.join("grapt.json"),
            format!(
                r#"{{"sandbox":{{"writable_roots":[{:?}]}}}}"#,
                canonical_temp.to_string_lossy()
            ),
        )
        .map_err(|e| e.to_string())?;
        let sources_temp = isolated(&workspace, dir.path())?;
        let temp_plan = Plan::read(&workspace, &sources_temp)
            .map_err(|e| e.to_string())?
            .ok_or("sandbox plan absent")?;
        let anchor =
            canonical_temp.join(format!("grapt-scratch-{}", nix::unistd::geteuid().as_raw()));
        assert!(
            temp_plan.protected.contains(&anchor),
            "Unix scratch anchor must be protected when user writable_roots overlaps temp: {:?}",
            temp_plan.protected
        );
        // Plan::filesystem() must also deny the Unix scratch anchor upfront so
        // WriteTarget preview rejects grants inside grapt-scratch-<euid>.
        let anchor_id = grapt_types::PathIdentity::canonical(path_text(&anchor));
        assert!(
            plan.filesystem().deny().contains(&anchor_id),
            "Unix scratch anchor must be in Plan::filesystem() deny list"
        );

        // Verify Plan::read stays strictly read-only on an isolated temp parent
        // (no pre-existing ambient anchor) while launch-time ensure creates 0700.
        let isolated_temp = dir.path().join("isolated-temp");
        std::fs::create_dir(&isolated_temp).map_err(|e| e.to_string())?;
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&isolated_temp, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
        let mut isolated_protected = Vec::new();
        config::protect_unix_scratch_anchor(&mut isolated_protected, &isolated_temp)
            .map_err(|e| e.to_string())?;
        let isolated_anchor = crate::scratch::unix_scratch_anchor_path(&isolated_temp);
        assert!(isolated_protected.contains(&isolated_anchor));
        assert!(
            !isolated_anchor.exists(),
            "read-only planning must not create the Unix scratch anchor on disk"
        );
        crate::scratch::ensure_unix_scratch_anchor(&isolated_temp).map_err(|e| e.to_string())?;
        let anchor_mode = std::fs::symlink_metadata(&isolated_anchor)
            .map_err(|e| e.to_string())?
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(anchor_mode, 0o700, "launch-time anchor must be mode 0700");

        // Late write targets via Plan::add_write_target overlapping at or below
        // the Unix scratch anchor must also disable private_temp_parent and
        // protect the anchor.
        let mut late_plan = plan.clone();
        late_plan
            .add_write_target(&anchor.join("nested-grant"))
            .map_err(|e| e.to_string())?;
        assert!(
            late_plan.private_temp_parent().is_none(),
            "late write target below anchor must disable private_temp_parent"
        );
        assert!(
            late_plan.protected.contains(&anchor),
            "late write target below anchor must protect the Unix scratch anchor"
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn scoped_grant_preview_rejects_target_inside_unix_scratch_anchor() -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::Builder::new()
        .prefix("grapt-sandbox-preview-anchor-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    let workspace = dir.path().join("workspace");
    let isolated_temp = dir.path().join("isolated-temp");
    std::fs::create_dir(&workspace).map_err(|e| e.to_string())?;
    std::fs::create_dir(&isolated_temp).map_err(|e| e.to_string())?;
    std::fs::set_permissions(&isolated_temp, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| e.to_string())?;
    let isolated_anchor =
        crate::scratch::ensure_unix_scratch_anchor(&isolated_temp).map_err(|e| e.to_string())?;
    let nested_in_anchor = isolated_anchor.join("nested-grant-target");
    std::fs::create_dir(&nested_in_anchor).map_err(|e| e.to_string())?;

    let sources = isolated(&workspace, dir.path())?;
    let mut plan = Plan::read(&workspace, &sources)
        .map_err(|e| e.to_string())?
        .ok_or("sandbox plan absent")?;
    plan.private_temp_parent = Some(isolated_temp);
    let preview_error = crate::WriteTarget::resolve(&plan.preview_policy(), &nested_in_anchor)
        .err()
        .ok_or("preview must reject scoped write target inside grapt-scratch-<euid>")?
        .to_string();
    assert!(
        preview_error.to_lowercase().contains("protected"),
        "preview rejection should explain protected scratch anchor: {preview_error}"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn unrelated_protected_path_sharing_anchor_basename_is_not_touched() -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::Builder::new()
        .prefix("grapt-sandbox-unrelated-anchor-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    let unrelated_parent = dir.path().join("unrelated-parent");
    let planned_parent = dir.path().join("planned-parent");
    std::fs::create_dir(&unrelated_parent).map_err(|e| e.to_string())?;
    std::fs::create_dir(&planned_parent).map_err(|e| e.to_string())?;
    std::fs::set_permissions(&planned_parent, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| e.to_string())?;

    // Unrelated directory with the same basename `grapt-scratch-<euid>` and
    // loose mode 0o755 (would fail 0700 verification if scanned by basename).
    let unrelated_entry = crate::scratch::unix_scratch_anchor_path(&unrelated_parent);
    std::fs::create_dir(&unrelated_entry).map_err(|e| e.to_string())?;
    std::fs::set_permissions(&unrelated_entry, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| e.to_string())?;

    // When no scratch anchor is planned, helper precreation does nothing.
    crate::posix::ensure_protected_scratch_anchor(None).map_err(|e| e.to_string())?;
    let mode_after_none = std::fs::symlink_metadata(&unrelated_entry)
        .map_err(|e| e.to_string())?
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(mode_after_none, 0o755);

    // When a specific scratch anchor is planned, ONLY that exact path is created/verified.
    let planned_anchor = crate::scratch::unix_scratch_anchor_path(&planned_parent);
    crate::posix::ensure_protected_scratch_anchor(Some(&planned_anchor))
        .map_err(|e| e.to_string())?;
    assert!(planned_anchor.is_dir());
    let mode_after_planned = std::fs::symlink_metadata(&unrelated_entry)
        .map_err(|e| e.to_string())?
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(
        mode_after_planned, 0o755,
        "unrelated protected path sharing anchor basename must not be touched"
    );
    Ok(())
}

#[test]
fn instruction_slots_targets_and_denied_ssh_enter_policy_and_fingerprint() -> Result<(), String> {
    let root = std::env::temp_dir().join(format!(
        "grapt-sandbox-instructions-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir(&root).map_err(|e| e.to_string())?;
    let result = (|| {
        let repo = root.join("repo");
        let subdir = repo.join("sub");
        let external = root.join("external-agents.md");
        for dir in [&repo, &repo.join(".git"), &subdir, &root.join("config")] {
            std::fs::create_dir(dir).map_err(|e| e.to_string())?;
        }
        std::fs::write(&external, "rules").map_err(|e| e.to_string())?;
        std::fs::write(
            root.join("config/grapt.json"),
            br#"{"sandbox":{"enabled":true}}"#,
        )
        .map_err(|e| e.to_string())?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&external, subdir.join("AGENTS.md"))
            .map_err(|e| e.to_string())?;
        #[cfg(windows)]
        std::fs::write(subdir.join("AGENTS.md"), "rules").map_err(|e| e.to_string())?;
        let sources = isolated(&subdir, &root)?;
        let plan = Plan::read(&subdir, &sources)
            .map_err(|e| e.to_string())?
            .ok_or("sandbox plan absent")?;
        let repo_root = std::fs::canonicalize(&repo).map_err(|e| e.to_string())?;
        let subdir_root = std::fs::canonicalize(&subdir).map_err(|e| e.to_string())?;
        for expected in [
            subdir_root.join("AGENTS.md"),
            subdir_root.join("AGENTS.override.md"),
            repo_root.join("AGENTS.md"),
            repo_root.join("AGENTS.override.md"),
        ] {
            assert!(
                plan.protected.contains(&expected),
                "missing protected instruction path: {}",
                expected.display()
            );
        }
        #[cfg(unix)]
        {
            let target = std::fs::canonicalize(&external).map_err(|e| e.to_string())?;
            assert!(
                plan.protected.contains(&target),
                "missing resolved symlink target: {}",
                target.display()
            );
        }
        let ssh = PathBuf::from(
            resolve_path(&sources.home_dir.join(".ssh")).map_err(|error| error.to_string())?,
        );
        assert!(plan.denied.contains(&ssh), "missing denied .ssh path");
        let ssh_id = grapt_types::PathIdentity::canonical(path_text(&ssh));
        assert!(
            plan.filesystem().read_deny().contains(&ssh_id),
            "denied .ssh path missing from capability read_deny domain"
        );
        let protected_only = grapt_types::ResolvedCapability::new(
            grapt_types::EffectClass::ProcessSpawn,
            None,
            grapt_types::FilesystemAuthority::new(
                plan.filesystem().read().to_vec(),
                plan.filesystem().write().to_vec(),
                vec![ssh_id.clone()],
            ),
            plan.egress(),
            plan.intended(),
        );
        let protected_and_denied = grapt_types::ResolvedCapability::new(
            grapt_types::EffectClass::ProcessSpawn,
            None,
            grapt_types::FilesystemAuthority::new(
                plan.filesystem().read().to_vec(),
                plan.filesystem().write().to_vec(),
                vec![ssh_id.clone()],
            )
            .with_read_deny(vec![ssh_id]),
            plan.egress(),
            plan.intended(),
        );
        assert_ne!(
            grapt_types::CapabilityId::derive(&protected_only),
            grapt_types::CapabilityId::derive(&protected_and_denied),
            "denied_paths must produce a distinct capability ID from protected_paths alone"
        );
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&root);
    result
}

/// A workspace deeper than the budget could hold per-ancestor configuration
/// slots for still gets a plan. Absent slots above it need no carveout; a slot
/// in an existing ancestor project directory stays protected, and a project
/// directory that appears after planning cannot be granted.
#[test]
fn a_deep_workspace_plans_within_budget_and_keeps_reachable_config_protected() -> Result<(), String>
{
    let root = std::env::temp_dir().join(format!(
        "grapt-sandbox-deep-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir(&root).map_err(|e| e.to_string())?;
    let result = (|| {
        let nested =
            |depth: usize| (0..depth).fold(root.join("deep"), |p, d| p.join(d.to_string()));
        let workspace = nested(32);
        for path in [&workspace, &root.join("config"), &nested(2).join(".grapt")] {
            std::fs::create_dir_all(path).map_err(|e| e.to_string())?;
        }
        let plan = Plan::read(&workspace, &isolated(&workspace, &root)?)
            .map_err(|e| e.to_string())?
            .ok_or("sandbox did not default on")?;
        let canonical = |path: PathBuf| std::fs::canonicalize(path).map_err(|e| e.to_string());
        let project = canonical(nested(2).join(".grapt"))?;
        assert!(plan.protected.contains(&project.join("grapt.json")));
        let ancestor = canonical(nested(5))?;
        assert!(!plan.protected.contains(&ancestor.join("grapt.json")));
        let late = ancestor.join(".grapt");
        assert!(plan.config_fences.contains(&late.join("grapt.json")));
        std::fs::create_dir(&late).map_err(|e| e.to_string())?;
        let refused = plan.clone().add_write_target(&late);
        assert!(
            matches!(refused, Err(SandboxConfigError::ProtectedConfigGrant(_))),
            "{refused:?}"
        );
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&root);
    result
}
