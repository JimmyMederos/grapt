//! Native file undo requires the exact reviewed immutable target and idle root.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::checkpoint::RestoreApplyOutcome;
use grapt_api::wire::{
    ApplicationFuture, SessionLookupApplicationError, SessionUndoApplicationError as Error,
    SessionUndoPreviewRequestDto, SessionUndoPreviewResponseDto, SessionUndoRequestDto,
    SessionUndoResponseDto, WireId,
};
use grapt_api::SealedPrincipal;
use grapt_store::gateway::GatewayError;
use grapt_types::{SessionId, WorkspaceCheckpointId};
use serde_json::json;

use super::{
    context, continuation, execution, read_projection,
    tools::coding::checkpoints::{self, Direction},
    wire_dto::{conflict, decode, invalid, unknown},
    ServerApplication,
};

#[cfg(test)]
#[path = "route_capacity_tests.rs"]
pub(in crate::dogfood) mod route_capacity_tests;

impl grapt_api::wire::SessionEditApplicationPort for ServerApplication {
    fn session_rewind_preview(
        &self,
        _principal: SealedPrincipal,
        session_id: WireId<SessionId>,
        request: grapt_api::wire::SessionRewindPreviewRequestDto,
    ) -> ApplicationFuture<
        grapt_api::wire::SessionRewindPreviewResponseDto,
        grapt_api::wire::SessionRewindApplicationError,
    > {
        let app = self.clone();
        off_worker(
            move || app.preview_rewind(session_id, request),
            |error| grapt_api::wire::SessionRewindApplicationError::Unknown(unknown(error)),
        )
    }

    fn session_rewind(
        &self,
        _principal: SealedPrincipal,
        session_id: WireId<SessionId>,
        request: grapt_api::wire::SessionRewindRequestDto,
    ) -> ApplicationFuture<
        grapt_api::wire::SessionRewindResponseDto,
        grapt_api::wire::SessionRewindApplicationError,
    > {
        let app = self.clone();
        off_worker(
            move || app.commit_rewind(session_id, request),
            |error| grapt_api::wire::SessionRewindApplicationError::Unknown(unknown(error)),
        )
    }

    fn session_undo_preview(
        &self,
        _principal: SealedPrincipal,
        session_id: WireId<SessionId>,
        _request: SessionUndoPreviewRequestDto,
    ) -> ApplicationFuture<SessionUndoPreviewResponseDto, Error> {
        let app = self.clone();
        off_worker(
            move || app.preview_restore(session_id.into_inner(), Direction::Undo),
            |error| Error::Unknown(unknown(error)),
        )
    }
    fn session_undo(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<SessionId>,
        request: SessionUndoRequestDto,
    ) -> ApplicationFuture<SessionUndoResponseDto, Error> {
        let app = self.clone();
        off_worker(
            move || {
                app.commit_restore(principal, session_id.into_inner(), request, Direction::Undo)
            },
            |error| Error::Unknown(unknown(error)),
        )
    }
    fn session_redo_preview(
        &self,
        _principal: SealedPrincipal,
        session_id: WireId<SessionId>,
        _request: SessionUndoPreviewRequestDto,
    ) -> ApplicationFuture<SessionUndoPreviewResponseDto, Error> {
        let app = self.clone();
        off_worker(
            move || app.preview_restore(session_id.into_inner(), Direction::Redo),
            |error| Error::Unknown(unknown(error)),
        )
    }
    fn session_redo(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<SessionId>,
        request: SessionUndoRequestDto,
    ) -> ApplicationFuture<SessionUndoResponseDto, Error> {
        let app = self.clone();
        off_worker(
            move || {
                app.commit_restore(principal, session_id.into_inner(), request, Direction::Redo)
            },
            |error| Error::Unknown(unknown(error)),
        )
    }
    fn session_shell(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<SessionId>,
        request: grapt_api::wire::SessionShellRequestDto,
    ) -> ApplicationFuture<(), grapt_api::wire::SessionShellApplicationError> {
        let app = self.clone();
        Box::pin(async move { app.run_user_shell(principal, session_id, request).await })
    }
    fn session_reconcile(
        &self,
        _principal: SealedPrincipal,
        session_id: WireId<SessionId>,
        _request: grapt_api::wire::SessionReconcileRequestDto,
    ) -> ApplicationFuture<
        grapt_api::wire::SessionReconcileResponseDto,
        grapt_api::wire::SessionReconcileApplicationError,
    > {
        let app = self.clone();
        off_worker(
            move || app.reconcile(session_id.into_inner()),
            |error| grapt_api::wire::SessionReconcileApplicationError::Unknown(unknown(error)),
        )
    }
}

/// Edit routes preflight and commit on the writer, which can block: the whole
/// body runs off the async worker. A task that failed may have committed.
fn off_worker<T: Send + 'static, E: Send + 'static>(
    work: impl FnOnce() -> Result<T, E> + Send + 'static,
    unknown: fn(String) -> E,
) -> ApplicationFuture<T, E> {
    Box::pin(async move {
        tokio::task::spawn_blocking(work)
            .await
            .map_err(|error| unknown(format!("the edit task failed: {error}")))?
    })
}

fn lookup(
    application: &ServerApplication,
    session: &SessionId,
    direction: Direction,
) -> Result<PathBuf, Error> {
    let record = context::session_record(application, session).map_err(lookup_error)?;
    if direction == Direction::Redo {
        refuse_plan(application, &record)?;
    }
    std::fs::canonicalize(record.placement.directory())
        .map_err(|error| Error::Conflict(conflict(error)))
}

fn lookup_error(error: SessionLookupApplicationError) -> Error {
    match error {
        SessionLookupApplicationError::Unavailable => Error::InvalidRequest(invalid(
            "History is temporarily unavailable; retry the request",
        )),
        SessionLookupApplicationError::SessionNotFound(value) => Error::SessionNotFound(value),
        SessionLookupApplicationError::InvalidRequest(value) => Error::InvalidRequest(value),
    }
}

/// Plan mode is read-only: a redo writes files, so it is refused there,
/// with the Session's whole ancestry deciding the mode as tool runs do.
fn refuse_plan(
    application: &ServerApplication,
    record: &grapt_session::SessionRecord,
) -> Result<(), Error> {
    let catalog = application.catalog_snapshot();
    let policy = super::permission_preset::effective(Path::new(&catalog.directory), record, |id| {
        context::session_record(application, id)
            .map_err(super::permission_preset::EffectivePolicyError::AncestorLookup)
    })
    .map_err(|error| Error::Conflict(conflict(error)))?;
    if policy.mode == grapt_types::SessionMode::Plan {
        return Err(Error::InvalidRequest(invalid(
            "Plan mode is read-only, so /redo cannot write files; switch out of plan mode, then run /redo again. Nothing changed.",
        )));
    }
    Ok(())
}

impl ServerApplication {
    fn undo_workspace(&self, root: &Path) -> Result<checkpoints::Workspace, Error> {
        let provider_catalog = self.catalog_snapshot();
        let service = Path::new(&provider_catalog.directory);
        let artifacts = Arc::new(
            execution::open_checkpoint_artifacts(service)
                .map_err(|error| Error::Unknown(unknown(error)))?,
        );
        checkpoints::Workspace::open(
            service,
            root,
            artifacts,
            Arc::clone(&self.clock) as Arc<dyn grapt_types::ClockAuthority + Send + Sync>,
            Arc::clone(&self.ids) as Arc<dyn grapt_types::IdAuthority + Send + Sync>,
        )
        .map_err(|error| Error::Conflict(conflict(error)))
    }

    fn preview_restore(
        &self,
        session: SessionId,
        direction: Direction,
    ) -> Result<SessionUndoPreviewResponseDto, Error> {
        let root = lookup(self, &session, direction)?;
        let _idle = self
            .wake_slots
            .reserve_workspace_idle(&root)
            .map_err(|error| Error::Conflict(conflict(error)))?;
        let workspace = self.undo_workspace(&root)?;
        let owner = session.clone();
        // The undo preflight reads on the writer, never behind WAL readers.
        let (workspace, selection) = read_projection::blocking(|| {
            self.inbox_gateway().exclusive_blocking(move |inbox| {
                continuation::require_resolved_effects(inbox.store(), &owner)
                    .map_err(|error| Error::Conflict(conflict(error)))?;
                let selection = workspace
                    .select(inbox.store(), &owner)
                    .map_err(|error| Error::Conflict(conflict(error)))?;
                Ok::<_, Error>((workspace, selection))
            })
        })
        .map_err(writer_failure)??;
        let (target, consequences) = workspace
            .preview_toward(&selection, direction)
            .map_err(|error| Error::Conflict(conflict(error)))?;
        decode(json!({"data":{
            "sessionID":session.as_str(),"inputID":selection.input.as_str(),"target":target.as_str(),
            "paths":selection.paths,"incompletePatches":selection.incomplete_patches,
            "writes":consequences.writes(),"deletes":consequences.deletes(),"bytes":consequences.bytes(),
        }})).map_err(|error| Error::Unknown(unknown(error)))
    }

    fn commit_restore(
        &self,
        principal: SealedPrincipal,
        session: SessionId,
        request: SessionUndoRequestDto,
        direction: Direction,
    ) -> Result<SessionUndoResponseDto, Error> {
        let root = lookup(self, &session, direction)?;
        let idle = self
            .wake_slots
            .reserve_workspace_idle(&root)
            .map_err(|error| Error::Conflict(conflict(error)))?;
        let _session_idle = self
            .wake_slots
            .reserve_idle(&session)
            .map_err(|error| Error::Conflict(conflict(error)))?;
        let workspace = self.undo_workspace(&root)?;
        let target = request.target().get().as_str();
        let target = (target.len() <= 256)
            .then(|| WorkspaceCheckpointId::new(target))
            .flatten()
            .ok_or_else(|| {
                Error::InvalidRequest(invalid("file undo requires its reviewed target"))
            })?;
        let (owner, input) = (session.clone(), request.input_id().get().as_inner().clone());
        let (workspace, selection, approval) = read_projection::blocking(|| {
            self.inbox_gateway().exclusive_blocking(move |inbox| {
                let (selection, approval) = workspace
                    .approve(
                        inbox.store(),
                        &owner,
                        (&input, &target),
                        principal,
                        direction,
                    )
                    .map_err(restore_error)?;
                Ok::<_, Error>((workspace, selection, approval))
            })
        })
        .map_err(writer_failure)??;
        let outcome = workspace
            .restore_toward(&selection, &idle, &approval, direction)
            .map_err(restore_error)?;
        let applied = match direction {
            Direction::Undo => "Patch files restored; /redo can re-apply the undone edits. Conversation history is unchanged.",
            Direction::Redo => "Undone edits re-applied. Conversation history is unchanged.",
        };
        let (status, message) = match outcome {
            RestoreApplyOutcome::Applied(_) => ("applied", applied),
            RestoreApplyOutcome::Quarantined(_) => ("quarantined", "File undo has uncertain partial effects. Inspect files before further edits. This operation will not apply again."),
            RestoreApplyOutcome::Ambiguous {..} => return Err(Error::Unknown(unknown("File undo could not confirm its journal. Retry the same undo to reconcile before further edits."))),
            RestoreApplyOutcome::Refused(crate::checkpoint::RestoreApplicationRefusal::ProviderReceiptMismatch) => ("quarantined", "File undo returned an inconsistent effect receipt. Inspect the files; its journal prevents replay."),
            RestoreApplyOutcome::Refused(_) => ("refused", "File undo refused before applying. Preview again after resolving the file or authority conflict."),
        };
        decode(json!({"data":{"sessionID":session.as_str(),"inputID":selection.input.as_str(),"target":approval.target().as_str(),"status":status,"message":message}}))
            .map_err(|error| Error::Unknown(unknown(error)))
    }
}

/// A writer job that never ran is retryable; one that may have run is unknown.
fn writer_failure(error: GatewayError) -> Error {
    if error.nothing_committed() {
        Error::Conflict(conflict(format!("{error}; retry the request")))
    } else {
        Error::Unknown(unknown(format!("{error}; preview again before retrying")))
    }
}

fn restore_error(error: checkpoints::RestoreFailure) -> Error {
    match error {
        checkpoints::RestoreFailure::Refused(reason) => Error::Conflict(conflict(reason)),
        checkpoints::RestoreFailure::Unknown(reason) => Error::Unknown(unknown(reason)),
    }
}
