use super::*;
use grapt_engine::file_undo::{capture_files, save_manifest as save, Manifest};
use grapt_store::{OsRandomIds, SystemClock};

type TestResult = Result<(), Box<dyn std::error::Error>>;
struct Root(PathBuf);
impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Save a checkpoint whose manifest records `path` changing from "before" to
/// "after" in `project`, leaving the file at "after".
fn changed_checkpoint(
    artifacts: &FilesystemArtifactStore,
    project: &Path,
    input: &MessageId,
    path: &Path,
) -> Result<WorkspaceCheckpointId, Box<dyn std::error::Error>> {
    let paths = [path.to_path_buf()];
    std::fs::write(project.join(path), b"before")?;
    let before = capture_files(artifacts, project.to_path_buf(), input.clone(), &paths)?;
    std::fs::write(project.join(path), b"after")?;
    let after = capture_files(artifacts, project.to_path_buf(), input.clone(), &paths)?;
    Ok(save(
        artifacts,
        &Manifest {
            root: project.to_path_buf(),
            input: input.clone(),
            origin: Some(file_undo::Origin::observation(
                &grapt_engine::checkpoint::VcsObserver::observe(
                    &mut file_undo::Observer::new(project.to_path_buf(), find_repository_root),
                    &PathIdentity::canonical(project.to_string_lossy()),
                ),
            )),
            files: before.files,
            expected: Some(after.files),
        },
    )?)
}

/// Place a human approval in the authority's single pending slot.
fn approve(authority: &HumanAuthority, approved: Approved) -> Result<(), &'static str> {
    *authority.0.lock().map_err(|_| "authority owner poisoned")? = Some(approved);
    Ok(())
}

#[test]
fn pu_native_restore_authority_matches_the_exact_operation_and_capability_once() -> TestResult {
    let ids = Arc::new(OsRandomIds::seed()?);
    let clock = Arc::new(SystemClock);
    let root = Root(std::env::temp_dir().join(format!("undo-authority-{}", ids.mint().as_str())));
    let service = root.0.join("profile");
    let project = root.0.join("project");
    std::fs::create_dir_all(&service)?;
    std::fs::create_dir(&project)?;
    let project = std::fs::canonicalize(project)?;
    let artifacts = Arc::new(FilesystemArtifactStore::open(
        service.join("artifacts"),
        vec![7; 32],
        Box::new(SystemClock),
    )?);
    let input: MessageId = "msg_undo_authority".parse()?;
    let path = PathBuf::from("a.txt");
    let target = changed_checkpoint(&artifacts, &project, &input, &path)?;
    let selected = UndoSelection {
        input,
        target,
        paths: vec![path],
        incomplete_patches: 0,
    };
    let workspace = Workspace::open(&service, &project, artifacts, clock, ids)?;
    let operation = Workspace::operation(Direction::Undo, &selected.target, 0)?;
    let plan = workspace
        .product
        .plan_restore(workspace.request(&operation, &selected.target)?)?;
    let another_plan = workspace
        .product
        .plan_restore(workspace.request(&operation, &selected.target)?)?;
    assert_ne!(
        plan.required_capability(),
        another_plan.required_capability()
    );
    let mut authority = workspace.authority.clone();
    assert!(matches!(
        authority.decide(&plan),
        RestoreAuthorityDecision::Refused
    ));
    let permission: PermissionId = "per_undo_authority".parse()?;
    for (operation, capability) in [
        (
            CheckpointOperationId::new("wrong_operation").ok_or("operation identity")?,
            plan.required_capability().clone(),
        ),
        (
            plan.operation().clone(),
            another_plan.required_capability().clone(),
        ),
    ] {
        approve(
            &authority,
            Approved {
                operation,
                capability,
                permission: permission.clone(),
            },
        )?;
        assert!(matches!(
            authority.decide(&plan),
            RestoreAuthorityDecision::Refused
        ));
        assert!(authority
            .0
            .lock()
            .map_err(|_| "authority owner poisoned")?
            .is_none());
    }
    approve(
        &authority,
        Approved {
            operation: plan.operation().clone(),
            capability: plan.required_capability().clone(),
            permission,
        },
    )?;
    assert!(matches!(
        authority.decide(&plan),
        RestoreAuthorityDecision::Granted { .. }
    ));
    assert!(matches!(
        authority.decide(&plan),
        RestoreAuthorityDecision::Refused
    ));
    Ok(())
}

#[test]
fn checkpoint_observer_respects_the_repository_ceiling() -> Result<(), std::io::Error> {
    let root =
        std::env::temp_dir().join(format!("grapt-checkpoint-ceiling-{}", std::process::id()));
    std::fs::create_dir(&root)?;
    for directory in [root.clone(), root.join("plain/nested")] {
        std::fs::create_dir_all(directory.join(".git"))?;
        std::fs::write(directory.join(".git/HEAD"), "ref: refs/heads/main\n")?;
    }
    std::fs::create_dir_all(root.join("broken/.git"))?;
    let result = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "tools::coding::checkpoints::owner::tests::ceiling_child",
            "--ignored",
            "--nocapture",
        ])
        .env("GRAPT_CHECKPOINT_CEILING_FIXTURE", &root)
        .env("GIT_CEILING_DIRECTORIES", &root)
        .status();
    let cleanup = std::fs::remove_dir_all(&root);
    let status = result?;
    cleanup?;
    assert!(
        status.success(),
        "checkpoint ceiling child failed: {status}"
    );
    Ok(())
}

#[test]
#[ignore = "isolated child of checkpoint_observer_respects_the_repository_ceiling"]
fn ceiling_child() -> TestResult {
    let root = PathBuf::from(
        std::env::var_os("GRAPT_CHECKPOINT_CEILING_FIXTURE").ok_or("missing ceiling fixture")?,
    );
    let observe = |directory: PathBuf| {
        grapt_engine::checkpoint::VcsObserver::observe(
            &mut file_undo::Observer::new(directory.clone(), find_repository_root),
            &PathIdentity::canonical(directory.to_string_lossy()),
        )
    };
    let plain = observe(root.join("plain"));
    assert!(matches!(plain.worktree(), WorktreeIdentity::Plain { .. }));
    assert_eq!(plain.baseline(), &VcsBaseline::NotVersioned);
    let broken = observe(root.join("broken"));
    assert!(matches!(broken.baseline(), VcsBaseline::Unavailable { .. }));
    for directory in [root.clone(), root.join("plain/nested")] {
        let observed = observe(directory);
        assert!(matches!(observed.worktree(), WorktreeIdentity::Git { .. }));
        assert!(matches!(observed.baseline(), VcsBaseline::GitUnborn { .. }));
    }
    Ok(())
}
