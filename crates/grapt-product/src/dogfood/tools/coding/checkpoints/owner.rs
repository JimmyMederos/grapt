//! Live checkpoint composition uses the existing product owner and journal.
use super::FileUndoError;
use crate::checkpoint::{
    AuthorityEvidence, CheckpointEngine, FileRestoreJournal, RestoreApplyOutcome,
    RestoreAuthorityDecision, RestoreAuthorityPort, RestorePlanRequest, RestoreRecoveryOutcome,
};
use grapt_api::SealedPrincipal;
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_types::*;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::{attribution::UndoSelection, manifest, observer::Observer, provider};
use crate::checkpoint::{CheckpointProductError, WorkspaceCheckpointProduct};
use crate::dogfood::orphaned_effects::require_resolved_effects;

/// Which way a reviewed file restore goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::dogfood) enum Direction {
    /// Back to each file's state before the turn's edits.
    Undo,
    /// Forward again, to the state the turn's undo replaced.
    Redo,
}

/// Each undo and redo of one turn is a journal operation of its own; an
/// applied pair opens the next cycle. Manifests are content-addressed, so
/// the cycle is what keeps a later undo of the same turn distinct.
const MAX_RESTORE_CYCLES: u32 = 64;

/// The two restore targets of one turn: its undo and the inverse redo.
struct Targets {
    undo: WorkspaceCheckpointId,
    redo: WorkspaceCheckpointId,
}

impl Targets {
    fn of(&self, direction: Direction) -> &WorkspaceCheckpointId {
        match direction {
            Direction::Undo => &self.undo,
            Direction::Redo => &self.redo,
        }
    }
}

/// A restore the journal names: its operation and target.
struct Restore {
    operation: CheckpointOperationId,
    target: WorkspaceCheckpointId,
}

/// Consent for one reviewed checkpoint in one native workspace.
pub(in crate::dogfood) struct ApprovedUndo {
    root: PathBuf,
    target: WorkspaceCheckpointId,
    input: MessageId,
    principal: SealedPrincipal,
}
impl ApprovedUndo {
    /// The reviewed restore target this consent covers.
    pub(in crate::dogfood) fn target(&self) -> &WorkspaceCheckpointId {
        &self.target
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

    fn permits(&self, root: &Path, target: &WorkspaceCheckpointId, input: &MessageId) -> bool {
        self.root == root && &self.target == target && &self.input == input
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

pub(in crate::dogfood) struct Workspace {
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
pub(in crate::dogfood) enum RestoreFailure {
    #[error("{0}")]
    Refused(#[source] FileUndoError),
    #[error("{0}")]
    Unknown(#[source] FileUndoError),
}

fn preview_failure(error: CheckpointProductError) -> FileUndoError {
    match error {
        CheckpointProductError::Checkpoint(crate::checkpoint::CheckpointError::Provider(
            crate::checkpoint::ProviderRefusal::PreconditionsChanged,
        )) => FileUndoError::UndoPreconditionsChanged(error),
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
            return Err(FileUndoError::ServiceInsideWorkspace);
        }
        let root_text = root.to_str().ok_or(FileUndoError::RootNotUtf8)?;
        let journal_root = service
            .join("restore-journal")
            .join(manifest::hash(root_text.as_bytes()));
        std::fs::create_dir_all(&journal_root)?;
        let journal = FileRestoreJournal::open(journal_root)?;
        let authority = HumanAuthority(Arc::new(Mutex::new(None)));
        let engine = CheckpointEngine::new(
            Box::new(provider::Provider {
                artifacts: Arc::clone(&artifacts),
                root: root.clone(),
                planned: None,
            }),
            Box::new(Observer { root: root.clone() }),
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
    /// the reviewed input is still eligible and `target` is still its
    /// restore that way. A redo's input must also be the latest edited turn.
    pub(in crate::dogfood) fn approve(
        &self,
        store: &grapt_store::EventStore,
        session: &SessionId,
        (input, target): (&MessageId, &WorkspaceCheckpointId),
        principal: SealedPrincipal,
        direction: Direction,
    ) -> Result<(UndoSelection, ApprovedUndo), RestoreFailure> {
        require_resolved_effects(store, session)
            .map_err(FileUndoError::UnsettledEffects)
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
                return Err(RestoreFailure::Refused(FileUndoError::SelectionChanged));
            }
        }
        let reviewed = self
            .targets(&selection)
            .map_err(RestoreFailure::Refused)?
            .of(direction)
            .clone();
        if &reviewed != target || &selection.input != input {
            return Err(RestoreFailure::Refused(FileUndoError::SelectionChanged));
        }
        let approval = ApprovedUndo {
            root: self.root.clone(),
            target: reviewed,
            input: selection.input.clone(),
            principal,
        };
        Ok((selection, approval))
    }

    pub(super) fn capture(
        &self,
        input: &MessageId,
        paths: &[PathBuf],
    ) -> Result<(WorkspaceCheckpointRef, super::origin::Origin), FileUndoError> {
        let manifest =
            manifest::capture_files(&self.artifacts, self.root.clone(), input.clone(), paths)?;
        let checkpoint = manifest::save(&self.artifacts, &manifest)?;
        let operation = CheckpointOperationId::new(format!("capture_{}", checkpoint.as_str()))
            .ok_or(FileUndoError::InvalidCaptureIdentity)?;
        let receipt = self.product.capture(
            operation,
            self.root_identity()?,
            vec![provider::lane().map_err(FileUndoError::Provider)?],
        )?;
        match receipt.outcome() {
            CheckpointCaptureOutcome::Captured { anchor, .. } if anchor.fidelity().is_exact() => {
                Ok((
                    anchor.checkpoint().clone(),
                    super::origin::Origin::anchor(anchor.as_ref()),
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
            .ok_or(FileUndoError::RootNotUtf8)
    }

    /// The turn's undo target and its inverse: the same files and origin,
    /// with each file's before- and after-image swapped.
    fn targets(&self, selection: &UndoSelection) -> Result<Targets, FileUndoError> {
        let undo = manifest::load(&self.artifacts, &selection.target)?;
        let after = undo
            .expected
            .clone()
            .ok_or(FileUndoError::MissingUndoPreconditions)?;
        let redo = manifest::save(
            &self.artifacts,
            &manifest::Manifest {
                root: undo.root.clone(),
                input: undo.input.clone(),
                origin: undo.origin.clone(),
                files: after,
                expected: Some(undo.files),
            },
        )?;
        Ok(Targets {
            undo: selection.target.clone(),
            redo,
        })
    }

    fn operation(
        direction: Direction,
        target: &WorkspaceCheckpointId,
        cycle: u32,
    ) -> Result<CheckpointOperationId, FileUndoError> {
        let verb = match direction {
            Direction::Undo => "undo",
            Direction::Redo => "redo",
        };
        // The first cycle keeps the original undo operation identity.
        let id = match cycle {
            0 => format!("{verb}_{}", target.as_str()),
            cycle => format!("{verb}_{}_{cycle}", target.as_str()),
        };
        CheckpointOperationId::new(id).ok_or(FileUndoError::InvalidUndoIdentity)
    }

    /// Whether the journal holds an applied receipt for `operation`.
    fn applied(&self, operation: &CheckpointOperationId) -> Result<bool, FileUndoError> {
        match self.product.recover(operation) {
            Ok(RestoreRecoveryOutcome::Applied(_)) => Ok(true),
            Ok(RestoreRecoveryOutcome::Quarantined(_) | RestoreRecoveryOutcome::Refused(_)) => {
                Ok(false)
            }
            Err(CheckpointProductError::Checkpoint(
                crate::checkpoint::CheckpointError::Journal(
                    crate::checkpoint::JournalError::Missing
                    | crate::checkpoint::JournalError::Incomplete,
                ),
            )) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// The restore `direction` names now. Each applied undo-then-redo pair
    /// opens the next cycle; a redo needs its cycle's undo applied.
    fn restore_for(
        &self,
        selection: &UndoSelection,
        direction: Direction,
    ) -> Result<Restore, FileUndoError> {
        let targets = self.targets(selection)?;
        let mut cycle = 0;
        loop {
            let undone = self.applied(&Self::operation(Direction::Undo, &targets.undo, cycle)?)?;
            let redone =
                undone && self.applied(&Self::operation(Direction::Redo, &targets.redo, cycle)?)?;
            if !redone {
                if direction == Direction::Redo && !undone {
                    return Err(FileUndoError::NothingToRedo);
                }
                let target = targets.of(direction).clone();
                return Ok(Restore {
                    operation: Self::operation(direction, &target, cycle)?,
                    target,
                });
            }
            cycle += 1;
            if cycle == MAX_RESTORE_CYCLES {
                return Err(FileUndoError::RestoreCycleBound);
            }
        }
    }

    fn request(&self, restore: &Restore) -> Result<RestorePlanRequest, FileUndoError> {
        let operation = restore.operation.clone();
        let reference = WorkspaceCheckpointRef::new(
            CheckpointProviderId::new("native-patch-artifacts")
                .ok_or(FileUndoError::InvalidProviderIdentity)?,
            CheckpointProviderVersion::new("1").ok_or(FileUndoError::InvalidProviderVersion)?,
            restore.target.clone(),
        );
        let expires = self
            .clock
            .now()
            .as_millis()
            .checked_add(60_000)
            .ok_or(FileUndoError::UndoExpiryOverflow)?;
        RestorePlanRequest::new(
            operation,
            reference,
            self.root_identity()?,
            vec![provider::lane().map_err(FileUndoError::Provider)?],
            Timestamp::from_millis(expires),
            RealizedEnforcement::HarnessOnly,
        )
        .map_err(FileUndoError::from)
    }

    fn recover(
        &self,
        request: &RestorePlanRequest,
    ) -> Result<Option<RestoreApplyOutcome>, FileUndoError> {
        match self.product.recover(request.operation()) {
            Ok(RestoreRecoveryOutcome::Applied(receipt)) => {
                return Ok(Some(RestoreApplyOutcome::Applied(receipt)))
            }
            Ok(RestoreRecoveryOutcome::Quarantined(receipt)) => {
                return Ok(Some(RestoreApplyOutcome::Quarantined(receipt)))
            }
            Ok(RestoreRecoveryOutcome::Refused(receipt)) => {
                let crate::checkpoint::ReconciledState::Refused(reason) = receipt.state() else {
                    return Err(FileUndoError::JournalRefusalNotTerminal);
                };
                return Ok(Some(RestoreApplyOutcome::Refused(
                    crate::checkpoint::RestoreApplicationRefusal::Provider(reason.clone()),
                )));
            }
            Err(CheckpointProductError::Checkpoint(
                crate::checkpoint::CheckpointError::Journal(
                    crate::checkpoint::JournalError::Missing
                    | crate::checkpoint::JournalError::Incomplete,
                ),
            )) => {}
            Err(error) => return Err(error.into()),
        }
        Ok(None)
    }

    /// The target a restore in `direction` would apply, and what it writes.
    pub fn preview_toward(
        &self,
        selection: &UndoSelection,
        direction: Direction,
    ) -> Result<(WorkspaceCheckpointId, RestoreConsequences), FileUndoError> {
        let restore = self.restore_for(selection, direction)?;
        match self.recover(&self.request(&restore)?)? {
            Some(RestoreApplyOutcome::Applied(_)) => return Err(FileUndoError::AlreadyApplied),
            Some(RestoreApplyOutcome::Quarantined(_)) => return Err(FileUndoError::Quarantined),
            Some(RestoreApplyOutcome::Refused(_) | RestoreApplyOutcome::Ambiguous { .. }) => {
                return Err(FileUndoError::PreviouslyRefusedOrAmbiguous);
            }
            None => {}
        }
        self.product
            .plan_restore(self.request(&restore)?)
            .map(|plan| (restore.target, plan.consequences().clone()))
            .map_err(preview_failure)
    }

    /// Apply the approved restore in `direction` through the journal.
    pub fn restore_toward(
        &self,
        selection: &UndoSelection,
        idle: &crate::dogfood::wake_custody::WorkspaceIdleReservation,
        approval: &ApprovedUndo,
        direction: Direction,
    ) -> Result<RestoreApplyOutcome, RestoreFailure> {
        let restore = self
            .restore_for(selection, direction)
            .map_err(RestoreFailure::Refused)?;
        if !idle.matches(&self.root)
            || !approval.permits(&self.root, &restore.target, &selection.input)
        {
            return Err(RestoreFailure::Refused(
                FileUndoError::MissingApprovalOrCustody,
            ));
        }
        let request = self.request(&restore).map_err(RestoreFailure::Refused)?;
        if let Some(outcome) = self.recover(&request).map_err(RestoreFailure::Unknown)? {
            return Ok(outcome);
        }
        let authority = self.authority.clone();
        // Lock the existing engine once, plan, invoke
        // this grant callback, then apply through CheckpointEngine. Rescue
        // scope and exact authority cannot interleave with another operation.
        self.product
            .plan_and_apply_restore(
                self.request(&restore).map_err(RestoreFailure::Refused)?,
                |plan| {
                    if let (Ok(mut held), Some(permission)) =
                        (authority.0.lock(), approval.permission(plan))
                    {
                        *held = Some(Approved {
                            operation: plan.operation().clone(),
                            capability: plan.required_capability().clone(),
                            permission,
                        });
                    }
                },
            )
            .map_err(|error| match error {
                CheckpointProductError::Checkpoint(
                    crate::checkpoint::CheckpointError::Journal(_),
                ) => RestoreFailure::Unknown(error.into()),
                _ => RestoreFailure::Refused(preview_failure(error)),
            })
    }
}

#[cfg(test)]
#[path = "owner_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "durability_tests.rs"]
mod durability_tests;
