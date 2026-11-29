//! Native file undo requires the exact reviewed immutable target and idle root.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::checkpoint::RestoreApplyOutcome;
use grapt_api::u3a::{
    ApplicationFuture, SessionLookupApplicationError, SessionUndoApplicationError as Error,
    SessionUndoPreviewRequestDto, SessionUndoPreviewResponseDto, SessionUndoRequestDto,
    SessionUndoResponseDto, WireId,
};
use grapt_api::SealedPrincipal;
use grapt_types::{SessionId, WorkspaceCheckpointId};
use serde_json::json;

use super::{
    context, continuation, execution,
    tools::coding::checkpoints,
    wire_dto::{conflict, decode, invalid, ready, unknown},
    ServerApplication,
};

impl grapt_api::u3a::SessionEditApplicationPort for ServerApplication {
    fn session_rewind_preview(
        &self,
        _principal: SealedPrincipal,
        session_id: WireId<SessionId>,
        request: grapt_api::u3a::SessionRewindPreviewRequestDto,
    ) -> ApplicationFuture<
        grapt_api::u3a::SessionRewindPreviewResponseDto,
        grapt_api::u3a::SessionRewindApplicationError,
    > {
        ready(self.preview_rewind(session_id, request))
    }

    fn session_rewind(
        &self,
        _principal: SealedPrincipal,
        session_id: WireId<SessionId>,
        request: grapt_api::u3a::SessionRewindRequestDto,
    ) -> ApplicationFuture<
        grapt_api::u3a::SessionRewindResponseDto,
        grapt_api::u3a::SessionRewindApplicationError,
    > {
        ready(self.commit_rewind(session_id, request))
    }

    fn session_undo_preview(
        &self,
        _principal: SealedPrincipal,
        session_id: WireId<SessionId>,
        _request: SessionUndoPreviewRequestDto,
    ) -> ApplicationFuture<SessionUndoPreviewResponseDto, Error> {
        ready(self.preview_undo(session_id.into_inner()))
    }
    fn session_undo(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<SessionId>,
        request: SessionUndoRequestDto,
    ) -> ApplicationFuture<SessionUndoResponseDto, Error> {
        ready(self.commit_undo(principal, session_id.into_inner(), request))
    }
    fn session_reconcile(
        &self,
        _principal: SealedPrincipal,
        session_id: WireId<SessionId>,
        _request: grapt_api::u3a::SessionReconcileRequestDto,
    ) -> ApplicationFuture<
        grapt_api::u3a::SessionReconcileResponseDto,
        grapt_api::u3a::SessionReconcileApplicationError,
    > {
        ready(self.reconcile(session_id.into_inner()))
    }
}

fn lookup(application: &ServerApplication, session: &SessionId) -> Result<PathBuf, Error> {
    let record = context::session_record(application, session).map_err(|error| match error {
        SessionLookupApplicationError::Unavailable => Error::InvalidRequest(invalid(
            "History is temporarily unavailable; retry the request",
        )),
        SessionLookupApplicationError::SessionNotFound(value) => Error::SessionNotFound(value),
        SessionLookupApplicationError::InvalidRequest(value) => Error::InvalidRequest(value),
    })?;
    std::fs::canonicalize(record.placement.directory())
        .map_err(|error| Error::Conflict(conflict(error)))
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

    fn preview_undo(&self, session: SessionId) -> Result<SessionUndoPreviewResponseDto, Error> {
        let root = lookup(self, &session)?;
        let _idle = self
            .wake_slots
            .reserve_workspace_idle(&root)
            .map_err(|error| Error::Conflict(conflict(error)))?;
        let workspace = self.undo_workspace(&root)?;
        let inbox = self.lock_inbox();
        continuation::require_resolved_effects(inbox.store(), &session)
            .map_err(|error| Error::Conflict(conflict(error)))?;
        let selection = workspace
            .select(inbox.store(), &session)
            .map_err(|error| Error::Conflict(conflict(error)))?;
        let consequences = workspace
            .preview(&selection)
            .map_err(|error| Error::Conflict(conflict(error)))?;
        decode(json!({"data":{
            "sessionID":session.as_str(),"inputID":selection.input.as_str(),"target":selection.target.as_str(),
            "paths":selection.paths,"incompletePatches":selection.incomplete_patches,
            "writes":consequences.writes(),"deletes":consequences.deletes(),"bytes":consequences.bytes(),
        }})).map_err(|error| Error::Unknown(unknown(error)))
    }

    fn commit_undo(
        &self,
        principal: SealedPrincipal,
        session: SessionId,
        request: SessionUndoRequestDto,
    ) -> Result<SessionUndoResponseDto, Error> {
        let root = lookup(self, &session)?;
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
        let (selection, approval) = workspace
            .approve_undo(
                self.lock_inbox().store(),
                &session,
                request.input_id().get().as_inner(),
                &target,
                principal,
            )
            .map_err(restore_error)?;
        let outcome = workspace
            .restore(&selection, &idle, &approval)
            .map_err(restore_error)?;
        let (status, message) = match outcome {
            RestoreApplyOutcome::Applied(_) => ("applied", "Patch files restored. Conversation history is unchanged."),
            RestoreApplyOutcome::Quarantined(_) => ("quarantined", "File undo has uncertain partial effects. Inspect files before further edits. This operation will not apply again."),
            RestoreApplyOutcome::Ambiguous {..} => return Err(Error::Unknown(unknown("File undo could not confirm its journal. Retry the same undo to reconcile before further edits."))),
            RestoreApplyOutcome::Refused(crate::checkpoint::RestoreApplicationRefusal::ProviderReceiptMismatch) => ("quarantined", "File undo returned an inconsistent effect receipt. Inspect the files; its journal prevents replay."),
            RestoreApplyOutcome::Refused(_) => ("refused", "File undo refused before applying. Preview again after resolving the file or authority conflict."),
        };
        decode(json!({"data":{"sessionID":session.as_str(),"inputID":selection.input.as_str(),"target":selection.target.as_str(),"status":status,"message":message}}))
            .map_err(|error| Error::Unknown(unknown(error)))
    }
}

fn restore_error(error: checkpoints::RestoreFailure) -> Error {
    match error {
        checkpoints::RestoreFailure::Refused(reason) => Error::Conflict(conflict(reason)),
        checkpoints::RestoreFailure::Unknown(reason) => Error::Unknown(unknown(reason)),
    }
}
