//! Canonical patch receipts remain visible after conversation rewind.
use super::{FileContext, FileUndoError};
use grapt_engine::file_undo::{self, AppliedPatch, UndoSelection};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::event::session_patch::{self, PatchReceiptFact};
use grapt_store::EventStore;
use grapt_types::{DeterministicAuthorities, MessageId, SessionId, ToolTerminalArtifact};
use std::collections::BTreeSet;
use std::path::Path;
use tokio::sync::SemaphorePermit;

pub(super) async fn record(
    context: &FileContext<'_>,
    receipt: &AppliedPatch,
    publication: SemaphorePermit<'static>,
) -> Result<(), FileUndoError> {
    let bytes = serde_json::to_vec(&receipt.encode()?)?;
    let reference =
        file_undo::capture_artifact(context.artifacts, &bytes, session_patch::MAX_RECEIPT_BYTES)?;
    let artifact = ToolTerminalArtifact::new(reference, grapt_types::CaptureDisposition::Complete)
        .ok_or(FileUndoError::IncompleteReceiptArtifact)?;
    let fact = PatchReceiptFact::new(
        context.session.clone(),
        context.input.clone(),
        context.call.clone(),
        artifact,
    )?;
    let clock = context.clock.clone();
    let ids = context.ids.clone();
    let gateway = context.gateway.clone();
    // The files changed before this await. Keep the receipt and publication
    // permit with an owner that still runs if the tool caller is cancelled.
    tokio::spawn(async move {
        let _publication = publication;
        let result = gateway
            .exclusive(move |inbox| {
                let authorities = DeterministicAuthorities::new(&*clock, &*ids);
                grapt_session::patch_receipt::record(inbox.store_mut(), &authorities, &fact)
            })
            .await
            .map_err(|error| {
                if error.nothing_committed() {
                    FileUndoError::ReceiptGateway(error)
                } else {
                    FileUndoError::ReceiptCommitUnconfirmed(error)
                }
            })
            .and_then(|result| result.map_err(FileUndoError::RecordReceipt));
        if let Err(error) = &result {
            crate::diagnostics::report(format!("patch receipt could not be saved: {error}"));
        }
        result
    })
    .await
    .map_err(|error| FileUndoError::ReceiptOwnerStopped(Box::new(error)))?
}

fn fact(
    kind: &str,
    raw: Option<String>,
    session: &SessionId,
) -> Result<PatchReceiptFact, FileUndoError> {
    if kind != "session.patch.receipt.1" {
        return Err(FileUndoError::PatchReceipt("has an unsupported version"));
    }
    let raw = raw.ok_or(FileUndoError::PatchReceipt("exceeds its event read bound"))?;
    let value = serde_json::from_str(&raw)?;
    let fact = session_patch::decode(&value)?;
    if fact.session() != session {
        return Err(FileUndoError::PatchReceipt("belongs to another Session"));
    }
    Ok(fact)
}

pub(crate) fn select(
    store: &EventStore,
    artifacts: &FilesystemArtifactStore,
    root: &Path,
    session: &SessionId,
) -> Result<UndoSelection, FileUndoError> {
    let conn = store.connection();
    let mut query = conn.prepare(
        "SELECT type, CASE WHEN length(CAST(data AS BLOB)) <= 8192 THEN data END
         FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
         AND type LIKE 'session.patch.receipt.%' ORDER BY seq DESC LIMIT 1",
    )?;
    let mut rows = query.query([session.as_str()])?;
    let row = rows.next()?.ok_or(FileUndoError::NoRecordedPatchFiles)?;
    let kind: String = row.get(0)?;
    let raw: Option<String> = row.get(1)?;
    let input: MessageId = fact(&kind, raw, session)?.input().clone();
    select_input(store, artifacts, root, session, &input)
}

pub(super) fn select_input(
    store: &EventStore,
    artifacts: &FilesystemArtifactStore,
    root: &Path,
    session: &SessionId,
    input: &MessageId,
) -> Result<UndoSelection, FileUndoError> {
    let conn = store.connection();
    let mut query = conn.prepare(
        "SELECT type, CASE WHEN length(CAST(data AS BLOB)) <= 8192 THEN data END
         FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
         AND type LIKE 'session.patch.receipt.%' AND CASE WHEN json_valid(data) = 0 THEN 1
         WHEN json_type(data, '$.inputID') IS NOT 'text' THEN 1
         ELSE json_extract(data, '$.inputID') = ?2 END ORDER BY seq LIMIT 129",
    )?;
    let mut rows = query.query((session.as_str(), input.as_str()))?;
    let mut calls = BTreeSet::new();
    let mut receipts = Vec::new();
    while let Some(row) = rows.next()? {
        if receipts.len() == 128 {
            return Err(FileUndoError::TurnBound("128-patch"));
        }
        let kind: String = row.get(0)?;
        let raw = row.get(1)?;
        let fact = fact(&kind, raw, session)?;
        if fact.input() != input || !calls.insert(fact.call().clone()) {
            return Err(FileUndoError::PatchReceipt(
                "has foreign or duplicate call coordinates",
            ));
        }
        let bytes = file_undo::fetch_artifact(
            artifacts,
            fact.receipt().reference(),
            session_patch::MAX_RECEIPT_BYTES,
        )?;
        let value = serde_json::from_slice(&bytes)?;
        receipts.push(AppliedPatch::decode(&value)?);
    }
    file_undo::select_patches(artifacts, root, input, &receipts)
}
