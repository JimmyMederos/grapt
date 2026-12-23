//! Live checkpoint composition uses the existing product owner and journal.
use super::FileUndoError;
use grapt_api::SealedPrincipal;
use grapt_engine::checkpoint::{
    AuthorityEvidence, CheckpointEngine, FileRestoreJournal, RestoreApplyOutcome,
    RestoreAuthorityDecision, RestoreAuthorityPort, RestorePlanRequest, RestoreRecoveryOutcome,
    RESTORE_JOURNALS,
};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_types::*;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use grapt_engine::file_undo::{self, UndoSelection};

struct PatchFileWriter;

impl file_undo::UndoFileWriter for PatchFileWriter {
    fn create_bytes(
        &self,
        root: &Path,
        path: &Path,
        content: &[u8],
        restored_mode: Option<u32>,
    ) -> Result<(), file_undo::UndoWriteError> {
        crate::tools::coding::patch::create_bytes(root, path, content, restored_mode)
            .map(|_| ())
            .map_err(file_undo::UndoWriteError::new)
    }

    fn stage_with_mode(
        &self,
        write: file_undo::StagedWrite<'_>,
        commit_checked: impl FnOnce() -> Result<(), FileUndoError>,
    ) -> Result<(), file_undo::UndoWriteError> {
        enum CommitError {
            Check(FileUndoError),
            Patch(crate::tools::coding::patch::PatchError),
        }
        impl From<crate::tools::coding::patch::PatchError> for CommitError {
            fn from(error: crate::tools::coding::patch::PatchError) -> Self {
                Self::Patch(error)
            }
        }
        let staged = crate::tools::coding::patch::stage_with_mode(
            write.root,
            write.path,
            write.content,
            write.owner,
            write.tag,
            write.mode,
        )
        .map_err(file_undo::UndoWriteError::new)?;
        staged
            .commit_checked(|| commit_checked().map_err(CommitError::Check))
            .map_err(|error| match error {
                CommitError::Check(error) => file_undo::UndoWriteError::new(error),
                CommitError::Patch(error) => file_undo::UndoWriteError::new(error),
            })
    }
}

fn find_repository_root(
    path: &Path,
    max_ancestors: usize,
) -> Result<Option<&Path>, file_undo::RepositoryRootError> {
    crate::locations::repository_root_with_limit(path, max_ancestors)
        .map_err(file_undo::RepositoryRootError::new)
}
use crate::application::orphaned_effects::require_resolved_effects;
use grapt_engine::checkpoint::{CheckpointProductError, WorkspaceCheckpointProduct};

/// Which way a reviewed file restore goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Direction {
    /// Back to each file's state before the turn's edits.
    Undo,
    /// Forward again, to the state the turn's undo replaced.
    Redo,
}

impl Direction {
    fn verb(self) -> &'static str {
        match self {
            Self::Undo => "undo",
            Self::Redo => "redo",
        }
    }

    fn flipped(self) -> Self {
        match self {
            Self::Undo => Self::Redo,
            Self::Redo => Self::Undo,
        }
    }
}

/// Every undo and redo attempt of one turn takes the next journal slot:
/// slot 0 is the turn's first undo, and each applied restore flips the
/// direction the next slot takes. Both verbs name the turn's undo target.
const MAX_RESTORE_SLOTS: u32 = 128;

/// One journaled restore of a turn and its settled outcome.
struct Recorded {
    direction: Direction,
    operation: CheckpointOperationId,
    outcome: RestoreRecoveryOutcome,
}

/// What a turn's journal allows next.
enum Next {
    /// The slot a new restore in `direction` takes; `last` is the direction
    /// of the latest applied restore.
    Open {
        direction: Direction,
        operation: CheckpointOperationId,
        last: Option<Direction>,
    },
    /// A restore left uncertain partial effects: no further restore runs.
    Quarantined,
    /// Every slot is journaled; only a replay of one of them answers.
    Bound,
}

/// A turn's restore journal, walked from its first slot.
struct History {
    recorded: Vec<Recorded>,
    next: Next,
}

impl History {
    /// The reviewed operation of a `direction` restore, or why none is next.
    fn open(&self, direction: Direction) -> Result<&CheckpointOperationId, FileUndoError> {
        match &self.next {
            Next::Quarantined => Err(FileUndoError::Quarantined),
            Next::Bound => Err(FileUndoError::RestoreCycleBound),
            Next::Open {
                direction: next,
                operation,
                ..
            } if *next == direction => Ok(operation),
            Next::Open { last, .. } => Err(match (direction, last) {
                (Direction::Undo, _) => FileUndoError::AlreadyApplied,
                (Direction::Redo, Some(Direction::Redo)) => FileUndoError::RedoAlreadyApplied,
                (Direction::Redo, Some(Direction::Undo) | None) => FileUndoError::NothingToRedo,
            }),
        }
    }
}

/// Consent for one reviewed checkpoint in one native workspace.
pub(crate) struct ApprovedUndo {
    root: PathBuf,
    operation: CheckpointOperationId,
    input: MessageId,
    principal: SealedPrincipal,
}
impl ApprovedUndo {
    /// The reviewed restore operation this consent covers, which the wire
    /// names as the restore's target.
    pub(crate) fn operation(&self) -> &CheckpointOperationId {
        &self.operation
    }

    fn permission(&self, plan: &grapt_types::SettledRestorePlan) -> Option<PermissionId> {
        let principal = self.principal.principal();
        // This is the identity of a native command consent, not a model-tool
        // permission request. Bind the journal's evidence to its sealed actor
        // and the exact settled restore capability.
        let digest = grapt_store::event::canonical_hash_hex(&json!({
            "subject":principal.receipt().subject().as_str(),
            "policy":principal.receipt().policy().as_str(),
            "directoryGeneration":principal.generation().value(),
            "client":principal.client().as_str(),
            "recipient":principal.recipient().as_str(),
            "capability":plan.required_capability().as_str(),
        }));
        format!("per_native_undo_{digest}").parse().ok()
    }

    fn permits(&self, root: &Path, input: &MessageId) -> bool {
        self.root == root && &self.input == input
    }
}

#[derive(Debug)]
struct Approved {
    operation: CheckpointOperationId,
    capability: CheckpointRestoreCapabilityId,
    permission: PermissionId,
}

#[derive(Debug, Clone)]
struct HumanAuthority(Arc<Mutex<Option<Approved>>>);

impl RestoreAuthorityPort for HumanAuthority {
    fn decide(&mut self, plan: &SettledRestorePlan) -> RestoreAuthorityDecision {
        let Ok(mut held) = self.0.lock() else {
            return RestoreAuthorityDecision::Refused;
        };
        let Some(approved) = held.take() else {
            return RestoreAuthorityDecision::Refused;
        };
        if &approved.operation != plan.operation()
            || &approved.capability != plan.required_capability()
        {
            return RestoreAuthorityDecision::Refused;
        }
        RestoreAuthorityDecision::Granted {
            capability: approved.capability,
            evidence: AuthorityEvidence::new(approved.permission),
        }
    }
}

pub(crate) struct Workspace {
    root: PathBuf,
    artifacts: Arc<FilesystemArtifactStore>,
    product: WorkspaceCheckpointProduct,
    authority: HumanAuthority,
    clock: Arc<dyn ClockAuthority + Send + Sync>,
}

impl core::fmt::Debug for Workspace {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Workspace")
            .field("root", &self.root)
            .field("product", &self.product)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RestoreFailure {
    #[error("{0}")]
    Refused(#[source] FileUndoError),
    #[error("{0}")]
    Unknown(#[source] FileUndoError),
}

fn preview_failure(error: CheckpointProductError) -> FileUndoError {
    match error {
        CheckpointProductError::Checkpoint(
            grapt_engine::checkpoint::CheckpointError::Provider(
                grapt_engine::checkpoint::ProviderRefusal::PreconditionsChanged,
            ),
        ) => FileUndoError::UndoPreconditionsChanged(error),
        _ => FileUndoError::Product(error),
    }
}

impl Workspace {
    pub fn open(
        service: &Path,
        root: &Path,
        artifacts: Arc<FilesystemArtifactStore>,
        clock: Arc<dyn ClockAuthority + Send + Sync>,
        ids: Arc<dyn IdAuthority + Send + Sync>,
    ) -> Result<Self, FileUndoError> {
        let root = std::fs::canonicalize(root)?;
        let service = std::fs::canonicalize(service)?;
        if service.starts_with(&root) {
            return Err(FileUndoError::FileUndo(
                "requires its service profile outside the workspace",
            ));
        }
        let root_text = root
            .to_str()
            .ok_or(FileUndoError::Checkpoint("root is not UTF-8"))?;
        let journal_root = service
            .join(RESTORE_JOURNALS)
            .join(file_undo::hash_bytes(root_text.as_bytes()));
        std::fs::create_dir_all(&journal_root)?;
        let journal = FileRestoreJournal::open(journal_root)?;
        let authority = HumanAuthority(Arc::new(Mutex::new(None)));
        let engine = CheckpointEngine::new(
            Box::new(file_undo::Provider::new(
                Arc::clone(&artifacts),
                root.clone(),
                PatchFileWriter,
            )),
            Box::new(file_undo::Observer::new(root.clone(), find_repository_root)),
            journal,
            Box::new(authority.clone()),
            Arc::clone(&clock),
            ids,
        )?;
        Ok(Self {
            root,
            artifacts,
            product: WorkspaceCheckpointProduct::new(engine),
            authority,
            clock,
        })
    }

    pub fn select(
        &self,
        store: &grapt_store::EventStore,
        session: &SessionId,
    ) -> Result<UndoSelection, FileUndoError> {
        super::receipts::select(store, &self.artifacts, &self.root, session)
    }

    /// Consent for one reviewed restore in `direction`, created only after
    /// the reviewed input is still eligible and `operation` is one of its
    /// restore slots that way. A redo's input must also be the latest edited
    /// turn. Which slot may run, or replay, is settled when it applies.
    pub(crate) fn approve(
        &self,
        store: &grapt_store::EventStore,
        session: &SessionId,
        (input, operation): (&MessageId, &CheckpointOperationId),
        principal: SealedPrincipal,
        direction: Direction,
    ) -> Result<(UndoSelection, ApprovedUndo), RestoreFailure> {
        require_resolved_effects(store, session)
            .map_err(|error| FileUndoError::UnsettledEffects(error.to_string()))
            .map_err(RestoreFailure::Refused)?;
        let pending: bool = store
            .connection()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM session_pending WHERE session_id = ?1)",
                [session.as_str()],
                |row| row.get(0),
            )
            .map_err(|error| RestoreFailure::Unknown(error.into()))?;
        if pending {
            return Err(RestoreFailure::Refused(FileUndoError::PendingInput));
        }
        let selection =
            super::receipts::select_input(store, &self.artifacts, &self.root, session, input)
                .map_err(RestoreFailure::Refused)?;
        // Redo is offered only for the latest edited turn, as undo is.
        if direction == Direction::Redo {
            let latest = super::receipts::select(store, &self.artifacts, &self.root, session)
                .map_err(RestoreFailure::Refused)?;
            if latest.input != selection.input {
                return Err(RestoreFailure::Refused(FileUndoError::Changed {
                    what: "patch files",
                    when: "since the undo preview; preview again",
                }));
            }
        }
        if &selection.input != input
            || !(0..MAX_RESTORE_SLOTS).any(|slot| {
                Self::operation(direction, &selection.target, slot)
                    .is_ok_and(|candidate| &candidate == operation)
            })
        {
            return Err(RestoreFailure::Refused(FileUndoError::Changed {
                what: "patch files",
                when: "since the undo preview; preview again",
            }));
        }
        let approval = ApprovedUndo {
            root: self.root.clone(),
            operation: operation.clone(),
            input: selection.input.clone(),
            principal,
        };
        Ok((selection, approval))
    }

    pub(super) fn capture(
        &self,
        input: &MessageId,
        paths: &[PathBuf],
    ) -> Result<(WorkspaceCheckpointRef, file_undo::Origin), FileUndoError> {
        let manifest =
            file_undo::capture_files(&self.artifacts, self.root.clone(), input.clone(), paths)?;
        let checkpoint = file_undo::save_manifest(&self.artifacts, &manifest)?;
        let operation = CheckpointOperationId::new(format!("capture_{}", checkpoint.as_str()))
            .ok_or(FileUndoError::Checkpoint("capture identity is invalid"))?;
        let receipt = self.product.capture(
            operation,
            self.root_identity()?,
            vec![file_undo::patch_files_lane().map_err(FileUndoError::Provider)?],
        )?;
        match receipt.outcome() {
            CheckpointCaptureOutcome::Captured { anchor, .. } if anchor.fidelity().is_exact() => {
                Ok((
                    anchor.checkpoint().clone(),
                    file_undo::Origin::anchor(anchor.as_ref()),
                ))
            }
            CheckpointCaptureOutcome::Captured { .. }
            | CheckpointCaptureOutcome::Skipped { .. }
            | CheckpointCaptureOutcome::Refused { .. } => Err(FileUndoError::NoExactCapture),
        }
    }

    fn root_identity(&self) -> Result<PathIdentity, FileUndoError> {
        self.root
            .to_str()
            .map(PathIdentity::canonical)
            .ok_or(FileUndoError::Checkpoint("root is not UTF-8"))
    }

    /// The checkpoint a `direction` restore applies: the turn's undo target,
    /// or for a redo its saved inverse.
    fn target(
        &self,
        selection: &UndoSelection,
        direction: Direction,
    ) -> Result<WorkspaceCheckpointId, FileUndoError> {
        match direction {
            Direction::Undo => Ok(selection.target.clone()),
            Direction::Redo => file_undo::save_manifest(
                &self.artifacts,
                &file_undo::invert_manifest(file_undo::load_manifest(
                    &self.artifacts,
                    &selection.target,
                )?)?,
            ),
        }
    }

    fn operation(
        direction: Direction,
        undo: &WorkspaceCheckpointId,
        slot: u32,
    ) -> Result<CheckpointOperationId, FileUndoError> {
        // Slot 0 keeps the original undo operation identity.
        let id = match slot {
            0 => format!("{}_{}", direction.verb(), undo.as_str()),
            slot => format!("{}_{}_{slot}", direction.verb(), undo.as_str()),
        };
        CheckpointOperationId::new(id).ok_or(FileUndoError::Undo("identity is invalid"))
    }

    /// The settled journal outcome of `operation`, if it has one. Recovery
    /// settles a restore left applying as quarantined.
    fn recorded(
        &self,
        operation: &CheckpointOperationId,
    ) -> Result<Option<RestoreRecoveryOutcome>, FileUndoError> {
        match self.product.recover(operation) {
            Ok(outcome) => Ok(Some(outcome)),
            Err(CheckpointProductError::Checkpoint(
                grapt_engine::checkpoint::CheckpointError::Journal(
                    grapt_engine::checkpoint::JournalError::Missing
                    | grapt_engine::checkpoint::JournalError::Incomplete,
                ),
            )) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Walk the turn's restore slots. A refused restore wrote nothing, so the
    /// next slot retries the same direction; a quarantined one ends the walk.
    fn history(&self, selection: &UndoSelection) -> Result<History, FileUndoError> {
        let (mut direction, mut last, mut recorded) = (Direction::Undo, None, Vec::new());
        for slot in 0..MAX_RESTORE_SLOTS {
            let operation = Self::operation(direction, &selection.target, slot)?;
            let Some(outcome) = self.recorded(&operation)? else {
                let next = Next::Open {
                    direction,
                    operation,
                    last,
                };
                return Ok(History { recorded, next });
            };
            let settled = direction;
            let quarantined = match &outcome {
                RestoreRecoveryOutcome::Applied(_) => {
                    (last, direction) = (Some(direction), direction.flipped());
                    false
                }
                RestoreRecoveryOutcome::Refused(_) => false,
                RestoreRecoveryOutcome::Quarantined(_) => true,
            };
            recorded.push(Recorded {
                direction: settled,
                operation,
                outcome,
            });
            if quarantined {
                let next = Next::Quarantined;
                return Ok(History { recorded, next });
            }
        }
        let next = Next::Bound;
        Ok(History { recorded, next })
    }

    fn request(
        &self,
        operation: &CheckpointOperationId,
        target: &WorkspaceCheckpointId,
    ) -> Result<RestorePlanRequest, FileUndoError> {
        let operation = operation.clone();
        let reference = WorkspaceCheckpointRef::new(
            CheckpointProviderId::new("native-patch-artifacts")
                .ok_or(FileUndoError::Invalid("provider identity"))?,
            CheckpointProviderVersion::new("1")
                .ok_or(FileUndoError::Invalid("provider version"))?,
            target.clone(),
        );
        let expires = self
            .clock
            .now()
            .as_millis()
            .checked_add(60_000)
            .ok_or(FileUndoError::Undo("expiry exceeds clock range"))?;
        RestorePlanRequest::new(
            operation,
            reference,
            self.root_identity()?,
            vec![file_undo::patch_files_lane().map_err(FileUndoError::Provider)?],
            Timestamp::from_millis(expires),
            RealizedEnforcement::HarnessOnly,
        )
        .map_err(FileUndoError::from)
    }

    /// What `direction` restore would apply next: its reviewed operation,
    /// which the wire names as its target, and what it writes.
    pub fn preview_toward(
        &self,
        selection: &UndoSelection,
        direction: Direction,
    ) -> Result<(CheckpointOperationId, RestoreConsequences), FileUndoError> {
        let history = self.history(selection)?;
        let operation = history.open(direction)?;
        let target = self.target(selection, direction)?;
        self.product
            .plan_restore(self.request(operation, &target)?)
            .map(|plan| (operation.clone(), plan.consequences().clone()))
            .map_err(preview_failure)
    }

    /// Apply the approved `direction` restore through the journal. A retried
    /// or replayed commit of an already journaled slot answers that slot's
    /// receipt and writes nothing.
    pub fn restore_toward(
        &self,
        selection: &UndoSelection,
        idle: &grapt_engine::wake_custody::WorkspaceIdleReservation,
        approval: &ApprovedUndo,
        direction: Direction,
    ) -> Result<RestoreApplyOutcome, RestoreFailure> {
        if !idle.matches(&self.root) || !approval.permits(&self.root, &selection.input) {
            return Err(RestoreFailure::Refused(FileUndoError::FileUndo(
                "lacks exact native approval or workspace custody",
            )));
        }
        let history = self.history(selection).map_err(RestoreFailure::Refused)?;
        if let Some(recorded) = history
            .recorded
            .iter()
            .find(|recorded| recorded.operation == approval.operation)
        {
            if recorded.direction != direction {
                return Err(RestoreFailure::Refused(FileUndoError::Changed {
                    what: "patch files",
                    when: "since the undo preview; preview again",
                }));
            }
            return replayed(&recorded.outcome).map_err(RestoreFailure::Unknown);
        }
        let operation = history.open(direction).map_err(RestoreFailure::Refused)?;
        if operation != &approval.operation {
            return Err(RestoreFailure::Refused(FileUndoError::Changed {
                what: "patch files",
                when: "since the undo preview; preview again",
            }));
        }
        let target = self
            .target(selection, direction)
            .map_err(RestoreFailure::Refused)?;
        let request = self
            .request(operation, &target)
            .map_err(RestoreFailure::Refused)?;
        let authority = self.authority.clone();
        // Lock the existing engine once, plan, invoke
        // this grant callback, then apply through CheckpointEngine. Rescue
        // scope and exact authority cannot interleave with another operation.
        self.product
            .plan_and_apply_restore(request, |plan| {
                if let (Ok(mut held), Some(permission)) =
                    (authority.0.lock(), approval.permission(plan))
                {
                    *held = Some(Approved {
                        operation: plan.operation().clone(),
                        capability: plan.required_capability().clone(),
                        permission,
                    });
                }
            })
            .map_err(|error| match error {
                CheckpointProductError::Checkpoint(
                    grapt_engine::checkpoint::CheckpointError::Journal(_),
                ) => RestoreFailure::Unknown(error.into()),
                _ => RestoreFailure::Refused(preview_failure(error)),
            })
    }
}

/// A journaled restore's settled outcome, answered again on replay.
fn replayed(outcome: &RestoreRecoveryOutcome) -> Result<RestoreApplyOutcome, FileUndoError> {
    match outcome {
        RestoreRecoveryOutcome::Applied(receipt) => {
            Ok(RestoreApplyOutcome::Applied(receipt.clone()))
        }
        RestoreRecoveryOutcome::Quarantined(receipt) => {
            Ok(RestoreApplyOutcome::Quarantined(receipt.clone()))
        }
        RestoreRecoveryOutcome::Refused(receipt) => {
            let grapt_engine::checkpoint::ReconciledState::Refused(reason) = receipt.state() else {
                return Err(FileUndoError::JournalRefusalNotTerminal);
            };
            Ok(RestoreApplyOutcome::Refused(
                grapt_engine::checkpoint::RestoreApplicationRefusal::Provider(reason.clone()),
            ))
        }
    }
}

#[cfg(test)]
#[path = "owner_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "durability_tests.rs"]
mod durability_tests;
