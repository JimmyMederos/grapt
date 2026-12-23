//! Native file undo requires the exact reviewed immutable target and idle root.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use grapt_api::wire::{
    ApplicationFuture, SessionLookupApplicationError, SessionUndoApplicationError as Error,
    SessionUndoPreviewRequestDto, SessionUndoPreviewResponseDto, SessionUndoRequestDto,
    SessionUndoResponseDto, WireId,
};
use grapt_api::SealedPrincipal;
use grapt_engine::checkpoint::RestoreApplyOutcome;
use grapt_store::gateway::GatewayError;
use grapt_types::{CheckpointOperationId, SessionId};
use serde_json::json;

use crate::application::{context, read_projection, ServerApplication};
use crate::continuation;
use crate::tools::coding::checkpoints::{self, Direction};
use crate::wire_dto::{conflict, decode, invalid, unknown};

#[cfg(test)]
#[path = "route_capacity_tests.rs"]
pub(crate) mod route_capacity_tests;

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
            move || preview_restore(&app, session_id.into_inner(), Direction::Undo),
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
                commit_restore(
                    &app,
                    principal,
                    session_id.into_inner(),
                    request,
                    Direction::Undo,
                )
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
            move || preview_restore(&app, session_id.into_inner(), Direction::Redo),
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
                commit_restore(
                    &app,
                    principal,
                    session_id.into_inner(),
                    request,
                    Direction::Redo,
                )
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
    refuse_plan(application, &record, direction)?;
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

/// Plan mode is read-only: an undo or redo writes files, so both are refused
/// there, with the Session's whole ancestry deciding the mode as tool runs do.
fn refuse_plan(
    application: &ServerApplication,
    record: &grapt_session::SessionRecord,
    direction: Direction,
) -> Result<(), Error> {
    let policy = crate::agent_definitions::effective_policy(
        application.plugins.service_root(),
        record,
        |id| {
            context::ancestor_record(application, id)
                .map_err(crate::permission_preset::EffectivePolicyError::AncestorLookup)
        },
    )
    .map_err(|error| Error::Conflict(conflict(error)))?;
    if policy.mode == grapt_types::SessionMode::Plan {
        let command = match direction {
            Direction::Undo => "/undo",
            Direction::Redo => "/redo",
        };
        return Err(Error::InvalidRequest(invalid(format!(
            "Plan mode is read-only, so {command} cannot write files; switch out of plan mode, then run {command} again. Nothing changed."
        ))));
    }
    Ok(())
}

impl ServerApplication {
    fn undo_workspace(
        &self,
        session: &SessionId,
        root: &Path,
    ) -> Result<checkpoints::Workspace, Error> {
        let service = self.plugins.service_root();
        let artifacts = Arc::new(
            crate::production_backing::open_checkpoint_artifacts(service)
                .map_err(|error| Error::Unknown(unknown(error)))?
                .for_session(session),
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
}

fn preview_restore(
    application: &ServerApplication,
    session: SessionId,
    direction: Direction,
) -> Result<SessionUndoPreviewResponseDto, Error> {
    let root = lookup(application, &session, direction)?;
    let _idle = application
        .coordination
        .wake_slots
        .reserve_workspace_idle(&root)
        .map_err(|error| Error::Conflict(conflict(error)))?;
    let workspace = application.undo_workspace(&session, &root)?;
    let owner = session.clone();
    // The undo preflight reads on the writer, never behind WAL readers.
    let (workspace, selection) = read_projection::blocking(|| {
        application
            .inbox_gateway()
            .exclusive_blocking(move |inbox| {
                continuation::require_resolved_effects(inbox.store(), &owner)
                    .map_err(|error| Error::Conflict(conflict(error)))?;
                let selection = workspace
                    .select(inbox.store(), &owner)
                    .map_err(|error| Error::Conflict(conflict(error)))?;
                let shown = visible(inbox.store(), &owner, &selection.input)?;
                Ok::<_, Error>((workspace, (selection, shown)))
            })
    })
    .map_err(writer_failure)??;
    let (selection, shown) = selection;
    let (target, consequences) = workspace
        .preview_toward(&selection, direction)
        .map_err(|error| Error::Conflict(conflict(error)))?;
    let mut data = json!({
        "sessionID":session.as_str(),"inputID":selection.input.as_str(),"target":target.as_str(),
        "paths":selection.paths,"incompletePatches":selection.incomplete_patches,
        "writes":consequences.writes(),"deletes":consequences.deletes(),"bytes":consequences.bytes(),
    });
    if !shown {
        data["note"] = json!(match direction {
                Direction::Undo => "These edits came from a prompt no longer in the visible conversation.",
                Direction::Redo => "These edits came from a prompt that was rewound out of the visible conversation; re-applying puts them back without that prompt.",
            });
    }
    decode(json!({ "data": data })).map_err(|error| Error::Unknown(unknown(error)))
}

fn commit_restore(
    application: &ServerApplication,
    principal: SealedPrincipal,
    session: SessionId,
    request: SessionUndoRequestDto,
    direction: Direction,
) -> Result<SessionUndoResponseDto, Error> {
    let root = lookup(application, &session, direction)?;
    let idle = application
        .coordination
        .wake_slots
        .reserve_workspace_idle(&root)
        .map_err(|error| Error::Conflict(conflict(error)))?;
    let _session_idle = application
        .coordination
        .wake_slots
        .reserve_idle(&session)
        .map_err(|error| Error::Conflict(conflict(error)))?;
    // The mode may have changed before the Session was reserved.
    let record = context::session_record(application, &session).map_err(lookup_error)?;
    refuse_plan(application, &record, direction)?;
    let workspace = application.undo_workspace(&session, &root)?;
    let target = request.target().get().as_str();
    let target = (target.len() <= 256)
        .then(|| CheckpointOperationId::new(target))
        .flatten()
        .ok_or_else(|| {
            Error::InvalidRequest(invalid(match direction {
                Direction::Undo => "file undo requires its reviewed target",
                Direction::Redo => "file redo requires its reviewed target",
            }))
        })?;
    let (owner, input) = (session.clone(), request.input_id().get().as_inner().clone());
    let (workspace, selection, approval) = read_projection::blocking(|| {
        application
            .inbox_gateway()
            .exclusive_blocking(move |inbox| {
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
    application.clear_session_routing(&session);
    let (status, message) = settled(direction, outcome)?;
    decode(json!({"data":{"sessionID":session.as_str(),"inputID":selection.input.as_str(),"target":approval.operation().as_str(),"status":status,"message":message}}))
            .map_err(|error| Error::Unknown(unknown(error)))
}

/// Whether `input` is still in the Session's visible conversation; a rewind
/// hides the prompts it cut.
fn visible(
    store: &grapt_store::EventStore,
    session: &SessionId,
    input: &grapt_types::MessageId,
) -> Result<bool, Error> {
    use rusqlite::OptionalExtension as _;
    let connection = store.connection();
    let seq: Option<i64> = connection
        .query_row(
            "SELECT seq FROM session_message WHERE session_id = ?1 AND id = ?2",
            [session.as_str(), input.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| Error::Unknown(unknown(error)))?;
    let Some(seq) = seq else {
        return Ok(false);
    };
    let seq = u64::try_from(seq)
        .map_err(|_| Error::Unknown(unknown("the prompt's history sequence is corrupt")))?;
    let visibility = grapt_store::history_visibility::HistoryVisibility::read(connection, session)
        .map_err(|error| Error::Unknown(unknown(error)))?;
    Ok(visibility.contains(seq))
}

/// The wire status and message of a settled restore in `direction`.
fn settled(
    direction: Direction,
    outcome: RestoreApplyOutcome,
) -> Result<(&'static str, &'static str), Error> {
    use grapt_engine::checkpoint::RestoreApplicationRefusal::ProviderReceiptMismatch;
    Ok(match (direction, outcome) {
        (Direction::Undo, RestoreApplyOutcome::Applied(_)) => ("applied", "Patch files restored; /redo can re-apply the undone edits. Conversation history is unchanged."),
        (Direction::Redo, RestoreApplyOutcome::Applied(_)) => ("applied", "Undone edits re-applied. Conversation history is unchanged."),
        (Direction::Undo, RestoreApplyOutcome::Quarantined(_)) => ("quarantined", "File undo has uncertain partial effects. Inspect files before further edits. No further undo or redo of this turn will apply."),
        (Direction::Redo, RestoreApplyOutcome::Quarantined(_)) => ("quarantined", "File redo has uncertain partial effects. Inspect files before further edits. No further undo or redo of this turn will apply."),
        (Direction::Undo, RestoreApplyOutcome::Ambiguous { .. }) => return Err(Error::Unknown(unknown("File undo could not confirm its journal. Retry the same undo to reconcile before further edits."))),
        (Direction::Redo, RestoreApplyOutcome::Ambiguous { .. }) => return Err(Error::Unknown(unknown("File redo could not confirm its journal. Retry the same redo to reconcile before further edits."))),
        (Direction::Undo, RestoreApplyOutcome::Refused(ProviderReceiptMismatch)) => ("quarantined", "File undo returned an inconsistent effect receipt. Inspect the files; its journal prevents replay."),
        (Direction::Redo, RestoreApplyOutcome::Refused(ProviderReceiptMismatch)) => ("quarantined", "File redo returned an inconsistent effect receipt. Inspect the files; its journal prevents replay."),
        (Direction::Undo, RestoreApplyOutcome::Refused(_)) => ("refused", "File undo refused before writing. Run /undo to preview again after resolving the file or authority conflict."),
        (Direction::Redo, RestoreApplyOutcome::Refused(_)) => ("refused", "File redo refused before writing. Run /redo to preview again after resolving the file or authority conflict."),
    })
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
