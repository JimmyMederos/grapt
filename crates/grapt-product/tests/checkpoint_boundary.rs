use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn sealed_type_boundary_calls_have_one_production_owner() -> Result<(), Box<dyn std::error::Error>>
{
    let roots = [
        workspace_root().join("crates/grapt-engine/src"),
        workspace_root().join("crates/grapt-product/src"),
        workspace_root().join("crates/grapt-runtime/src"),
        workspace_root().join("crates/grapt-api/src"),
    ];
    let files = rust_files(&roots, 4_096)?;
    let expected = [
        "SettledRestorePlan::settle_at_provider_boundary(",
        "CheckpointRestoreAuthorityLease::issue_at_boundary(",
        "PlanPreconditionObservation::observe_at_provider_boundary(",
        "RestoreRescue::captured_at_provider_boundary(",
        "self.provider.apply_restore(admission)",
    ];
    for needle in expected {
        let occurrences = files
            .iter()
            .map(std::fs::read_to_string)
            .collect::<Result<Vec<_>, _>>()?
            .iter()
            .map(|source| source.matches(needle).count())
            .sum::<usize>();
        assert_eq!(
            occurrences, 1,
            "{needle} must have exactly one production owner"
        );
    }
    Ok(())
}

const ALLOWED_USE_PREFIXES: &[&str] = &[
    "crate::checkpoint::",
    "self::",
    "engine::",
    "journal::",
    "model::",
    "ports::",
    "record::",
    "std::",
    "core::",
    "alloc::",
    "grapt_types::",
    "serde::",
    "serde_json::",
    "sha2::",
    "thiserror::",
];

const FORBIDDEN_PATH_TOKENS: &[&str] = &[
    "crate::application",
    "crate::application_port",
    "crate::application_composition",
    "crate::compose",
    "crate::connection_setup",
    "crate::connections",
    "crate::hooks",
    "grapt_extensions::mcp",
    "crate::plugins",
    "crate::providers",
    "crate::server",
    "crate::stateengine",
    "crate::stateengine_seat",
    "crate::toolchain",
    "crate::tools",
    "crate::tool_entry",
    "crate::web_search",
    "crate::shell_environment",
    "crate::workspace_diff",
    "crate::process_control",
    "crate::workspace_worktree",
    "crate::sandbox_worktree_config",
    "crate::sandbox_worktree_notices",
    "crate::continuation",
    "grapt_extensions::compaction_config",
    "crate::context_projection",
    "crate::cache_scope",
    "crate::target_authority",
    "crate::instructions",
    "crate::agent_definitions",
    "crate::skills_watch",
    "crate::catalogs",
    "crate::catalog_config",
    "grapt_extensions::catalog_markdown",
    "crate::catalog_mcp",
    "crate::catalog_origin",
    "crate::source_cache",
    "grapt_extensions::source_file",
    "crate::background_child",
    "crate::capture",
    "crate::execution",
    "crate::execution_port",
    "crate::execution_started",
    "crate::execution_types",
    "crate::followup",
    "crate::interrupt_pending",
    "crate::production",
    "crate::production_backing",
    "crate::prompt_driver",
    "crate::prompt_extensions",
    "crate::prompt_images",
    "crate::prompt_submission",
    "crate::session_status",
    "crate::step_events",
    "crate::stream_diagnostics",
    "crate::subagent",
    "crate::usage",
    "crate::wake_admission",
    "grapt_engine::wake_custody",
    "grapt_extensions::authority_path",
    "crate::continuity_attention",
    "crate::continuity_packet",
    "crate::continuity_principal",
    "crate::form",
    "crate::form_catalog",
    "crate::global_form",
    "crate::global_form_events",
    "crate::history",
    "crate::history_compaction",
    "crate::history_coordinates",
    "crate::history_json",
    "crate::history_notices",
    "crate::hook_import",
    "crate::locations",
    "crate::mcp_config",
    "crate::mcp_content",
    "crate::path_display",
    "crate::permission",
    "crate::permission_preset",
    "crate::permission_view",
    "crate::permission_view_fault",
    "crate::plugin_runtime",
    "crate::saved_location",
    "crate::startup_recovery",
    "crate::assembly",
    "crate::backend_result",
    "crate::command_catalog_route",
    "crate::compact_route",
    "crate::fork_route",
    "crate::host_registration",
    "crate::host_resume",
    "crate::human_input",
    "grapt_extensions::legacy_names",
    "crate::mcp_auth_route",
    "crate::public_terminal",
    "crate::read_refusal",
    "crate::reconcile_route",
    "crate::rewind_route",
    "crate::session_capability_store",
    "crate::session_create",
    "crate::session_snapshot",
    "crate::shell_route",
    "crate::undo_route",
    "crate::wire_dto",
    "crate::writer_refusal",
    "grapt_runtime",
    "grapt_provider",
    "grapt_store",
    "grapt_api",
    "grapt_service",
    "grapt_session",
    "grapt_permission",
    "grapt_sandbox",
    "grapt_plugin",
    "grapt_extensions",
    "grapt_mcp",
    "grapt_tools::local",
    "grapt_worktree",
];

#[test]
fn checkpoint_module_stays_isolated_from_product_and_runtime_internals(
) -> Result<(), Box<dyn std::error::Error>> {
    let checkpoint_root = workspace_root().join("crates/grapt-engine/src/checkpoint");
    let mut files = rust_files(std::slice::from_ref(&checkpoint_root), 64)?;
    files.push(workspace_root().join("crates/grapt-engine/src/checkpoint.rs"));

    let mut violations = Vec::new();
    for path in files {
        let depth = checkpoint_module_depth(&checkpoint_root, &path);
        let source = std::fs::read_to_string(&path)?;
        for (idx, line) in source.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            if let Some(use_target) =
                strip_use_prefix(trimmed).filter(|target| !is_allowed_use(target, depth))
            {
                violations.push(format!(
                    "{}:{}: disallowed import `{use_target}` (depth {depth})",
                    path.display(),
                    idx + 1
                ));
            }
            for forbidden in FORBIDDEN_PATH_TOKENS {
                if trimmed.contains(forbidden) {
                    violations.push(format!(
                        "{}:{}: forbidden reference `{forbidden}`",
                        path.display(),
                        idx + 1
                    ));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "checkpoint module broke dependency isolation:\n{}",
        violations.join("\n")
    );
    Ok(())
}

#[test]
fn super_imports_cannot_escape_checkpoint_module_root() {
    let root = Path::new("crates/grapt-engine/src/checkpoint");
    assert_eq!(
        checkpoint_module_depth(root, Path::new("crates/grapt-engine/src/checkpoint.rs")),
        0
    );
    assert_eq!(
        checkpoint_module_depth(
            root,
            Path::new("crates/grapt-engine/src/checkpoint/engine.rs")
        ),
        1
    );
    assert_eq!(
        checkpoint_module_depth(
            root,
            Path::new("crates/grapt-engine/src/checkpoint/journal/atomic.rs")
        ),
        2
    );

    assert!(!is_allowed_use("super::application::Thing;", 0));
    assert!(!is_allowed_use("super::super::application::Thing;", 1));
    assert!(is_allowed_use("super::types::Thing;", 1));
    assert!(is_allowed_use("super::super::model::Thing;", 2));
    assert!(!is_allowed_use(
        "super::super::super::application::Thing;",
        2
    ));
}

fn checkpoint_module_depth(checkpoint_root: &Path, path: &Path) -> usize {
    let Ok(relative) = path.strip_prefix(checkpoint_root) else {
        return 0;
    };
    let components = relative.components().count();
    if relative.file_name().and_then(|name| name.to_str()) == Some("mod.rs") {
        components.saturating_sub(1)
    } else {
        components
    }
}

fn is_allowed_use(use_target: &str, depth: usize) -> bool {
    let mut rest = use_target;
    let mut super_count = 0usize;
    while let Some(after) = rest.strip_prefix("super::") {
        super_count += 1;
        rest = after;
    }
    if super_count > 0 {
        return super_count <= depth;
    }
    ALLOWED_USE_PREFIXES
        .iter()
        .any(|allowed| use_target.starts_with(allowed))
}

fn strip_use_prefix(line: &str) -> Option<&str> {
    let rest = if let Some(after) = line.strip_prefix("use ") {
        after
    } else if let Some(after) = line.strip_prefix("pub use ") {
        after
    } else {
        let after = line.strip_prefix("pub(")?;
        let (_, after_vis) = after.split_once(") use ")?;
        after_vis
    };
    Some(rest.trim_start())
}

fn rust_files(
    roots: &[PathBuf],
    maximum: usize,
) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    let mut pending = roots.to_vec();
    let mut files = Vec::new();
    while let Some(path) = pending.pop() {
        for entry in std::fs::read_dir(&path)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().and_then(|name| name.to_str()) != Some("tests") {
                    pending.push(path);
                }
            } else if path.extension().and_then(|extension| extension.to_str()) == Some("rs") {
                files.push(path);
                if files.len() > maximum {
                    return Err("Rust source inventory exceeded its bound".into());
                }
            }
        }
    }
    files.sort();
    Ok(files)
}
