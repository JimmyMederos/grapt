//! Preview must recover interrupted journal writes without replaying uncertain edits.
use super::*;
use crate::dogfood::tools::coding::checkpoints::manifest::{capture_files, save, Manifest};
use grapt_store::{OsRandomIds, SystemClock};

type TestResult = Result<(), Box<dyn std::error::Error>>;
struct Fixture {
    service: PathBuf,
    project: PathBuf,
    journal: PathBuf,
    workspace: Workspace,
    selected: UndoSelection,
    _root: Root,
}
struct Root(PathBuf);
impl Drop for Root {
    fn drop(&mut self) {
        let _removed = std::fs::remove_dir_all(&self.0);
    }
}

/// The journal file of `operation` in `project`'s restore journal.
fn journal_of(
    service: &Path,
    project: &Path,
    operation: &str,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    Ok(service
        .join("restore-journal")
        .join(manifest::hash(
            project.to_str().ok_or("UTF-8 project")?.as_bytes(),
        ))
        .join(format!("{}.json", manifest::hash(operation.as_bytes()))))
}

fn fixture() -> Result<Fixture, Box<dyn std::error::Error>> {
    let ids = Arc::new(OsRandomIds::seed()?);
    let root = std::env::temp_dir().join(format!("undo-durability-{}", ids.mint().as_str()));
    let service = root.join("profile");
    let project = root.join("project");
    std::fs::create_dir_all(&service)?;
    std::fs::create_dir(&project)?;
    let project = std::fs::canonicalize(project)?;
    let artifacts = Arc::new(FilesystemArtifactStore::open(
        service.join("artifacts"),
        vec![7; 32],
        Box::new(SystemClock),
    )?);
    let input: MessageId = "msg_undo_durability".parse()?;
    let paths = [PathBuf::from("a.txt")];
    std::fs::write(project.join(&paths[0]), b"before")?;
    let before = capture_files(&artifacts, project.clone(), input.clone(), &paths)?;
    std::fs::write(project.join(&paths[0]), b"after")?;
    let after = capture_files(&artifacts, project.clone(), input.clone(), &paths)?;
    let observation = crate::checkpoint::VcsObserver::observe(
        &mut Observer {
            root: project.clone(),
        },
        &PathIdentity::canonical(project.to_string_lossy()),
    );
    let target = save(
        &artifacts,
        &Manifest {
            root: project.clone(),
            input: input.clone(),
            origin: Some(super::super::origin::Origin::observation(&observation)),
            files: before.files,
            expected: Some(after.files),
        },
    )?;
    let selected = UndoSelection {
        input,
        target,
        paths: paths.to_vec(),
        incomplete_patches: 0,
    };
    let workspace = Workspace::open(&service, &project, artifacts, Arc::new(SystemClock), ids)?;
    assert!(
        workspace.preview_toward(&selected, Direction::Undo).is_ok(),
        "fixture has no initial undo preview"
    );
    let journal = journal_of(
        &service,
        &project,
        &format!("undo_{}", selected.target.as_str()),
    )?;
    Ok(Fixture {
        service,
        project,
        journal,
        workspace,
        selected,
        _root: Root(root),
    })
}

#[test]
fn torn_initial_undo_journal_preserves_evidence_and_allows_safe_preview() -> TestResult {
    let fixture = fixture()?;
    let damaged = br#"{"kind":"applying","schema":1,"operation":"#;
    std::fs::write(&fixture.journal, damaged)?;
    let result = fixture
        .workspace
        .preview_toward(&fixture.selected, Direction::Undo);
    assert!(
        result.is_ok(),
        "torn initial record permanently disabled undo: {result:?}"
    );
    let mut preserved = false;
    for entry in std::fs::read_dir(fixture.journal.parent().ok_or("journal directory")?)? {
        let path = entry?.path();
        if path.is_file() && std::fs::read(&path)? == damaged {
            preserved = true;
        }
    }
    assert!(preserved, "repair discarded the interrupted write evidence");
    assert_eq!(std::fs::read(fixture.project.join("a.txt"))?, b"after");
    Ok(())
}

#[test]
fn torn_initial_undo_journal_cannot_authorize_preview_over_later_edits() -> TestResult {
    let fixture = fixture()?;
    std::fs::write(
        &fixture.journal,
        br#"{"kind":"applying","schema":1,"operation":"#,
    )?;
    std::fs::write(fixture.project.join("a.txt"), b"human edit")?;
    assert!(
        fixture
            .workspace
            .preview_toward(&fixture.selected, Direction::Undo)
            .is_err(),
        "damaged journal bypassed file preconditions"
    );
    assert_eq!(std::fs::read(fixture.project.join("a.txt"))?, b"human edit");
    Ok(())
}

fn applying(fixture: &Fixture) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    applying_as(
        fixture,
        &format!("undo_{}", fixture.selected.target.as_str()),
    )
}

fn applying_as(
    fixture: &Fixture,
    operation: &str,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    Ok(serde_json::json!({
        "kind":"applying", "schema":1,
        "operation":operation,
        "plan":"restore-plan-fixture", "provider":"native-patch-artifacts", "version":"1",
        "checkpoint":fixture.selected.target.as_str(), "root_kind":"plain",
        "root":fixture.project.to_str().ok_or("UTF-8 project")?, "common_dir":null, "git_dir":null,
        "lanes":["patch-files"], "permission":"per_undo_fixture", "admitted_at_ms":1,
        "writes":1, "deletes":0, "bytes":6
    }))
}

#[test]
fn torn_terminal_undo_journal_keeps_the_admitted_operation_quarantined() -> TestResult {
    let fixture = fixture()?;
    let mut damaged = serde_json::to_vec(&applying(&fixture)?)?;
    damaged.extend_from_slice(b"\n{\"kind\":\"terminal\",\"schema\":1,\"state\":");
    std::fs::write(&fixture.journal, damaged)?;
    std::fs::write(fixture.project.join("a.txt"), b"uncertain partial edit")?;
    for _ in 0..2 {
        let error = fixture
            .workspace
            .preview_toward(&fixture.selected, Direction::Undo)
            .err()
            .ok_or("admitted undo became a fresh preview")?;
        assert!(
            error.to_string().contains("uncertain partial effects"),
            "valid Applying prefix did not reconcile to quarantine: {error}"
        );
    }
    assert_eq!(
        std::fs::read(fixture.project.join("a.txt"))?,
        b"uncertain partial edit"
    );
    Ok(())
}

#[test]
fn complete_invalid_undo_records_and_operation_mismatches_remain_corruption() -> TestResult {
    let fixture = fixture()?;
    let mut mismatched = applying(&fixture)?;
    mismatched["operation"] = serde_json::json!("different-operation");
    for damaged in [
        br#"{"kind":"applying","schema":2}"#.to_vec(),
        serde_json::to_vec(&mismatched)?,
    ] {
        std::fs::write(&fixture.journal, &damaged)?;
        let error = fixture
            .workspace
            .preview_toward(&fixture.selected, Direction::Undo)
            .err()
            .ok_or("complete corrupt journal became a fresh preview")?;
        assert!(
            error.to_string().contains("corrupt"),
            "complete invalid journal lost its explicit refusal: {error}"
        );
        assert_eq!(std::fs::read(&fixture.journal)?, damaged);
    }
    assert_eq!(std::fs::read(fixture.project.join("a.txt"))?, b"after");
    Ok(())
}

/// Journal `operation` of the fixture's turn, settled as `state`, or left
/// applying when `state` is `None`.
fn record(fixture: &Fixture, operation: &str, state: Option<&str>) -> TestResult {
    let mut bytes = serde_json::to_vec(&applying_as(fixture, operation)?)?;
    if let Some(state) = state {
        bytes.push(b'\n');
        let refusal = (state == "refused").then_some("preconditions-changed");
        bytes.extend(serde_json::to_vec(&serde_json::json!({
            "kind":"terminal","schema":1,"state":state,"refusal":refusal,
        }))?);
    }
    let path = journal_of(&fixture.service, &fixture.project, operation)?;
    std::fs::write(path, bytes)?;
    Ok(())
}

fn slot(fixture: &Fixture, verb: &str, slot: u32) -> String {
    let target = fixture.selected.target.as_str();
    match slot {
        0 => format!("{verb}_{target}"),
        slot => format!("{verb}_{target}_{slot}"),
    }
}

fn reviewed(fixture: &Fixture, direction: Direction) -> Result<String, FileUndoError> {
    fixture
        .workspace
        .preview_toward(&fixture.selected, direction)
        .map(|(operation, _)| operation.as_str().to_owned())
}

/// Each applied restore flips the direction the next slot takes; a redo is
/// planned as the exact inverse of the undo it re-applies.
#[test]
fn applied_restores_alternate_slots_and_name_the_next_one() -> TestResult {
    let fixture = fixture()?;
    assert_eq!(
        reviewed(&fixture, Direction::Undo)?,
        slot(&fixture, "undo", 0)
    );
    assert!(matches!(
        reviewed(&fixture, Direction::Redo),
        Err(FileUndoError::NothingToRedo)
    ));
    record(&fixture, &slot(&fixture, "undo", 0), Some("applied"))?;
    std::fs::write(fixture.project.join("a.txt"), b"before")?;
    assert!(matches!(
        reviewed(&fixture, Direction::Undo),
        Err(FileUndoError::AlreadyApplied)
    ));
    assert_eq!(
        reviewed(&fixture, Direction::Redo)?,
        slot(&fixture, "redo", 1)
    );
    record(&fixture, &slot(&fixture, "redo", 1), Some("applied"))?;
    std::fs::write(fixture.project.join("a.txt"), b"after")?;
    assert!(matches!(
        reviewed(&fixture, Direction::Redo),
        Err(FileUndoError::RedoAlreadyApplied)
    ));
    assert_eq!(
        reviewed(&fixture, Direction::Undo)?,
        slot(&fixture, "undo", 2)
    );
    Ok(())
}

/// A journaled refusal wrote nothing, so the next slot retries the same
/// direction instead of leaving the turn stuck.
#[test]
fn a_refused_restore_leaves_the_next_slot_open_in_the_same_direction() -> TestResult {
    let fixture = fixture()?;
    record(&fixture, &slot(&fixture, "undo", 0), Some("refused"))?;
    assert_eq!(
        reviewed(&fixture, Direction::Undo)?,
        slot(&fixture, "undo", 1)
    );
    assert!(matches!(
        reviewed(&fixture, Direction::Redo),
        Err(FileUndoError::NothingToRedo)
    ));
    Ok(())
}

/// A redo left applying settles as quarantined, and then neither direction
/// runs again, while the applied undo before it still answers its receipt.
#[test]
fn an_unsettled_redo_quarantines_both_directions_and_keeps_earlier_receipts() -> TestResult {
    let fixture = fixture()?;
    record(&fixture, &slot(&fixture, "undo", 0), Some("applied"))?;
    record(&fixture, &slot(&fixture, "redo", 1), None)?;
    std::fs::write(fixture.project.join("a.txt"), b"uncertain partial edit")?;
    for direction in [Direction::Undo, Direction::Redo, Direction::Undo] {
        assert!(
            matches!(
                reviewed(&fixture, direction),
                Err(FileUndoError::Quarantined)
            ),
            "{direction:?} ran past a quarantined redo"
        );
    }
    let history = fixture.workspace.history(&fixture.selected)?;
    let undo = history
        .recorded
        .iter()
        .find(|recorded| recorded.operation.as_str() == slot(&fixture, "undo", 0))
        .ok_or("the applied undo left the history")?;
    assert!(matches!(
        replayed(&undo.outcome)?,
        RestoreApplyOutcome::Applied(_)
    ));
    assert_eq!(
        std::fs::read(fixture.project.join("a.txt"))?,
        b"uncertain partial edit"
    );
    Ok(())
}

/// Once every slot is journaled no new restore runs, but the last one still
/// answers its receipt: a retry of the 128th restore after a lost reply
/// reconciles instead of meeting the bound.
#[test]
fn a_full_journal_refuses_new_restores_and_still_replays_the_last_slot() -> TestResult {
    let fixture = fixture()?;
    for index in 0..MAX_RESTORE_SLOTS {
        let verb = if index % 2 == 0 { "undo" } else { "redo" };
        record(&fixture, &slot(&fixture, verb, index), Some("applied"))?;
    }
    for direction in [Direction::Undo, Direction::Redo] {
        assert!(
            matches!(
                reviewed(&fixture, direction),
                Err(FileUndoError::RestoreCycleBound)
            ),
            "{direction:?} ran past the slot bound"
        );
    }
    let history = fixture.workspace.history(&fixture.selected)?;
    assert!(matches!(history.next, Next::Bound));
    let last = slot(&fixture, "redo", MAX_RESTORE_SLOTS - 1);
    let recorded = history
        .recorded
        .iter()
        .find(|recorded| recorded.operation.as_str() == last)
        .ok_or("the last slot left the history")?;
    assert_eq!(recorded.direction, Direction::Redo);
    assert!(matches!(
        replayed(&recorded.outcome)?,
        RestoreApplyOutcome::Applied(_)
    ));
    Ok(())
}
