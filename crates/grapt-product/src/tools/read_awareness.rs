//! Execution-time duplicate-read pointer receipts and stale-file awareness.
//!
//! Runs strictly AFTER tool authorization, workspace containment, and private
//! path checks inside `Dispatch`, so a denied or revoked file NEVER receives a
//! cached pointer receipt.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use grapt_engine::working_state::{
    canonical_path_key, sha256_hex, ObservedRead, ReadRangeKey, WorkingState,
};
use grapt_runtime::BoundedToolInput;
use grapt_sandbox::plan::PrivatePaths;
use grapt_types::{SessionId, ToolCallId, ToolFailureReason};

use super::{
    coding, decode_tool_input, documents, mcp_call, paths, read_window, runtime_context,
    BoundedU64, EditArguments, ReadArguments, FILE_EFFECT_MAX_BYTES,
};

/// Minimum file and captured output size (in bytes) before an unchanged
/// duplicate read returns a compact pointer receipt instead of inline text.
pub(super) const MIN_POINTER_RECEIPT_BYTES: u64 = 1_024;

const BINARY_PROBE_BYTES: usize = 8 * 1_024;
const RASTER_PROBE_BYTES: usize = 512;

/// Shared execution context passed from `Dispatch` into read/edit awareness.
pub(super) struct Context<'a> {
    pub(super) workspace: &'a runtime_context::ToolWorkspace,
    pub(super) store: &'a runtime_context::ToolStore,
    pub(super) session: &'a SessionId,
    pub(super) machine_output: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum ReadAction {
    PointerReceipt(Vec<u8>),
    FreshWithStaleNotice(String),
    FreshPlain,
}

struct ProbedFile {
    canonical_path: String,
    sha256: String,
    byte_len: u64,
}

/// Execute an authorized `read` or `view_image` with duplicate-read pointer
/// receipts and stale-file notices for model-facing text reads.
pub(super) async fn run_read_or_image(
    ctx: Context<'_>,
    explicit_image: bool,
    expected: PathBuf,
    input: &BoundedToolInput,
    image_receipt: &mut bool,
) -> Result<Vec<u8>, mcp_call::EffectFailure> {
    if explicit_image {
        let (root, input) = (ctx.workspace.root.clone(), input.clone());
        return tokio::task::spawn_blocking(move || super::image::run(&root, &expected, &input))
            .await
            .map_err(mcp_call::EffectFailure::caused_by)?
            .map_err(mcp_call::EffectFailure::caused_by);
    }
    match run_read(ctx, expected, input).await? {
        documents::ReadOutput::Text(bytes) => Ok(bytes),
        documents::ReadOutput::Image(bytes) => {
            *image_receipt = true;
            Ok(bytes)
        }
    }
}

async fn run_read(
    ctx: Context<'_>,
    expected: PathBuf,
    input: &BoundedToolInput,
) -> Result<documents::ReadOutput, mcp_call::EffectFailure> {
    let root = ctx.workspace.root.clone();
    let input_clone = input.clone();
    if !ctx.machine_output {
        let execution_trimmed = ctx.workspace.execution_trimmed.load(Ordering::Acquire);
        if let Some(action) = evaluate_read(
            &root,
            ctx.store,
            ctx.session,
            &expected,
            input,
            execution_trimmed,
        )
        .await
        {
            match action {
                ReadAction::PointerReceipt(bytes) => {
                    return Ok(documents::ReadOutput::Text(bytes));
                }
                ReadAction::FreshWithStaleNotice(notice) => {
                    let output = run_read_blocking(root, expected, input_clone).await?;
                    return Ok(match output {
                        documents::ReadOutput::Text(bytes) => {
                            documents::ReadOutput::Text(prepend_text_notice(&notice, bytes))
                        }
                        documents::ReadOutput::Image(bytes) => documents::ReadOutput::Image(bytes),
                    });
                }
                ReadAction::FreshPlain => {}
            }
        }
    }
    run_read_blocking(root, expected, input_clone).await
}

/// Execute an authorized `read_lines` with duplicate-read pointer receipts and
/// stale-file notices for model-facing calls.
pub(super) async fn run_read_lines(
    ctx: Context<'_>,
    expected: &coding::CodingTarget,
    target_path: &Path,
    private: Arc<PrivatePaths>,
    input: &BoundedToolInput,
) -> Result<Vec<u8>, mcp_call::EffectFailure> {
    let mut structured = false;
    let stale_notice = if !ctx.machine_output {
        let execution_trimmed = ctx.workspace.execution_trimmed.load(Ordering::Acquire);
        match evaluate_read_lines(
            &ctx.workspace.root,
            ctx.store,
            ctx.session,
            target_path,
            input,
            execution_trimmed,
        )
        .await
        {
            Some((ReadAction::PointerReceipt(bytes), _)) => return Ok(bytes),
            Some((ReadAction::FreshWithStaleNotice(notice), is_structured)) => {
                structured = is_structured;
                Some(notice)
            }
            Some((ReadAction::FreshPlain, _)) | None => None,
        }
    } else {
        None
    };
    let bytes = run_coding_read(&ctx.workspace.root, private, expected, input).await?;
    Ok(match stale_notice {
        Some(notice) if structured => insert_json_stale_notice(bytes, &notice),
        Some(notice) => prepend_text_notice(&notice, bytes),
        None => bytes,
    })
}

/// Compute an optional stale-file notice text before an authorized `edit`
/// mutates `expected`.
pub(super) async fn edit_stale_notice(
    ctx: Context<'_>,
    expected: &Path,
    input: &BoundedToolInput,
) -> Option<String> {
    if ctx.machine_output {
        return None;
    }
    let args: EditArguments = decode_tool_input(input).ok()?;
    let probed = probe_authorized_file(
        ctx.workspace.root.clone(),
        args.path.clone(),
        expected.to_path_buf(),
        true,
    )
    .await?;
    let state = project_state_for_path(
        ctx.store,
        ctx.session,
        &ctx.workspace.root,
        &probed.canonical_path,
    )
    .await?;
    let (prev_sha, prev_call, _) = state.latest_known_version(&probed.canonical_path)?;
    (prev_sha != probed.sha256).then(|| format_edit_stale_notice(&args.path, prev_call))
}

/// Attach a pre-computed stale-file notice as a JSON `"staleNotice"` field on a
/// successful `edit` receipt, preserving valid JSON for UI, diff, and hook
/// consumers.
pub(super) fn prepend_stale_notice(
    result: Result<Vec<u8>, mcp_call::EffectFailure>,
    notice: Option<String>,
) -> Result<Vec<u8>, mcp_call::EffectFailure> {
    match (result, notice) {
        (Ok(bytes), Some(notice)) => Ok(insert_json_stale_notice(bytes, &notice)),
        (other, _) => other,
    }
}

/// Run an authorized walk or line read off the async workers. It changes
/// nothing, so an interrupt may drop it and leave it to end alone.
pub(super) async fn run_coding_read(
    root: &Path,
    private: Arc<PrivatePaths>,
    target: &coding::CodingTarget,
    input: &BoundedToolInput,
) -> Result<Vec<u8>, mcp_call::EffectFailure> {
    let (root, target, input) = (root.to_path_buf(), target.clone(), input.clone());
    tokio::task::spawn_blocking(move || coding::run(&root, &private, &target, &input))
        .await
        .map_err(mcp_call::EffectFailure::caused_by)?
        .map_err(|error| {
            mcp_call::EffectFailure::from_source(ToolFailureReason::EffectFailed, error)
        })
}

async fn run_read_blocking(
    root: PathBuf,
    expected: PathBuf,
    input: BoundedToolInput,
) -> Result<documents::ReadOutput, mcp_call::EffectFailure> {
    tokio::task::spawn_blocking(move || documents::run_read_typed(&root, &expected, &input))
        .await
        .map_err(mcp_call::EffectFailure::caused_by)?
        .map_err(mcp_call::EffectFailure::caused_by)
}

async fn evaluate_read(
    root: &Path,
    store: &runtime_context::ToolStore,
    session: &SessionId,
    expected: &Path,
    input: &BoundedToolInput,
    execution_trimmed: bool,
) -> Option<ReadAction> {
    let args: ReadArguments = decode_tool_input(input).ok()?;
    let probed = probe_authorized_file(
        root.to_path_buf(),
        args.path.clone(),
        expected.to_path_buf(),
        false,
    )
    .await?;
    let state = project_state_for_path(store, session, root, &probed.canonical_path).await?;
    let range = ReadRangeKey::Read {
        offset: args.offset.map_or(1, BoundedU64::get),
        limit: args
            .limit
            .map_or(read_window::DEFAULT_READ_LINES, BoundedU64::get),
    };
    let suppress_pointers = args.force.unwrap_or(false) || execution_trimmed;
    Some(decide_read_action(
        &state,
        &probed.canonical_path,
        &args.path,
        &range,
        &probed.sha256,
        probed.byte_len,
        suppress_pointers,
    ))
}

async fn evaluate_read_lines(
    root: &Path,
    store: &runtime_context::ToolStore,
    session: &SessionId,
    expected: &Path,
    input: &BoundedToolInput,
    execution_trimmed: bool,
) -> Option<(ReadAction, bool)> {
    let args: coding::ReadLinesArguments = decode_tool_input(input).ok()?;
    let probed = probe_authorized_file(
        root.to_path_buf(),
        args.path.as_str().to_owned(),
        expected.to_path_buf(),
        false,
    )
    .await?;
    let state = project_state_for_path(store, session, root, &probed.canonical_path).await?;
    let structured = args.structured.unwrap_or(false);
    let range = ReadRangeKey::ReadLines {
        start_line: args.start_line.map_or(1, BoundedU64::get),
        start_column: args.start_column.map_or(1, BoundedU64::get),
        line_count: args.line_count.map_or(400, BoundedU64::get),
        structured,
    };
    let suppress_pointers = args.force.unwrap_or(false) || execution_trimmed;
    let action = decide_read_action(
        &state,
        &probed.canonical_path,
        args.path.as_str(),
        &range,
        &probed.sha256,
        probed.byte_len,
        suppress_pointers,
    );
    Some((action, structured))
}

async fn probe_authorized_file(
    root: PathBuf,
    requested: String,
    expected: PathBuf,
    writable: bool,
) -> Option<ProbedFile> {
    tokio::task::spawn_blocking(move || {
        let target = paths::resolve_existing_allowing_external(&root, &requested, writable).ok()?;
        if target != expected || target.is_dir() {
            return None;
        }
        let (sha256, byte_len) = probe_regular_text_sha256(&root, &target)?;
        let canonical_path = canonical_path_key(&target);
        Some(ProbedFile {
            canonical_path,
            sha256,
            byte_len,
        })
    })
    .await
    .ok()
    .flatten()
}

async fn project_state_for_path(
    store: &runtime_context::ToolStore,
    session: &SessionId,
    root: &Path,
    canonical_path: &str,
) -> Option<WorkingState> {
    let artifacts = Arc::clone(&store.artifacts);
    let session = session.clone();
    let root = root.to_path_buf();
    let target = canonical_path.to_owned();
    store
        .gateway
        .read_store(move |event_store| {
            WorkingState::project_for_path(event_store, &artifacts, &session, &root, Some(&target))
        })
        .await
        .ok()
        .and_then(Result::ok)
}

fn probe_regular_text_sha256(root: &Path, target: &Path) -> Option<(String, u64)> {
    let meta = std::fs::symlink_metadata(target).ok()?;
    if !meta.is_file() || grapt_tools::local::is_link(&meta) || meta.len() > FILE_EFFECT_MAX_BYTES {
        return None;
    }
    let base = if paths::is_outside_workspace(root, target) {
        target.parent().unwrap_or(root)
    } else {
        root
    };
    let file = grapt_tools::local::open_below(base, target).ok()?;
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(FILE_EFFECT_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > FILE_EFFECT_MAX_BYTES {
        return None;
    }
    if bytes[..bytes.len().min(BINARY_PROBE_BYTES)].contains(&0) {
        return None;
    }
    let probe_len = bytes.len().min(RASTER_PROBE_BYTES);
    if looks_like_raster(&bytes[..probe_len], bytes.len() > RASTER_PROBE_BYTES) {
        return None;
    }
    Some((sha256_hex(&bytes), bytes.len() as u64))
}

fn looks_like_raster(bytes: &[u8], truncated: bool) -> bool {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(&[0xFF, 0xD8, 0xFF])
        || (bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP")
    {
        return true;
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        let valid_utf8 = match std::str::from_utf8(bytes) {
            Ok(_) => true,
            Err(error) => truncated && error.error_len().is_none(),
        };
        let plain_text = valid_utf8
            && !bytes.contains(&0)
            && !bytes
                .iter()
                .any(|&b| b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r'));
        return !plain_text;
    }
    false
}

fn decide_read_action(
    state: &WorkingState,
    canonical_path: &str,
    display_path: &str,
    range: &ReadRangeKey,
    on_disk_sha256: &str,
    on_disk_len: u64,
    suppress_pointers: bool,
) -> ReadAction {
    if let Some((prev_sha, prev_call, _)) = state.latest_known_version(canonical_path) {
        if prev_sha != on_disk_sha256 {
            return ReadAction::FreshWithStaleNotice(format_read_stale_notice(
                display_path,
                prev_call,
            ));
        }
    }
    if !suppress_pointers && on_disk_len >= MIN_POINTER_RECEIPT_BYTES {
        if let Some(observed) = state.lookup_current_read(canonical_path, range) {
            if observed.sha256 == on_disk_sha256 && observed.byte_len >= MIN_POINTER_RECEIPT_BYTES {
                return ReadAction::PointerReceipt(
                    format_pointer_receipt(display_path, range, on_disk_len, observed).into_bytes(),
                );
            }
        }
    }
    ReadAction::FreshPlain
}

fn format_read_stale_notice(display_path: &str, prev_call: &ToolCallId) -> String {
    format!("{display_path} changed on disk since call {prev_call}; showing current content")
}

fn format_edit_stale_notice(display_path: &str, prev_call: &ToolCallId) -> String {
    format!("{display_path} changed on disk since call {prev_call} before this edit was applied")
}

fn format_pointer_receipt(
    display_path: &str,
    range: &ReadRangeKey,
    byte_len: u64,
    observed: &ObservedRead,
) -> String {
    let sha_prefix: String = observed.sha256.chars().take(12).collect();
    let range_desc = range.describe();
    let call_id = observed.call_id.as_str();
    let call_json = serde_json::json!(call_id);
    match observed.artifact_id.as_ref() {
        Some(art) => {
            let art_json = serde_json::json!(art.as_str());
            format!(
                "[Unchanged file in current context: {display_path} ({range_desc}, {byte_len} bytes, sha256 {sha_prefix}) — already read in call {call_id} (artifact {art}). Pass \"force\": true or call history({{\"call\":{call_json},\"artifact\":{art_json}}}) to retrieve full text.]\n"
            )
        }
        None => format!(
            "[Unchanged file in current context: {display_path} ({range_desc}, {byte_len} bytes, sha256 {sha_prefix}) — already read in call {call_id}. Pass \"force\": true or call history({{\"call\":{call_json}}}) to retrieve full text.]\n"
        ),
    }
}

fn prepend_text_notice(notice: &str, mut body: Vec<u8>) -> Vec<u8> {
    let header = format!("[Note: {notice}]\n");
    let mut out = Vec::with_capacity(header.len().saturating_add(body.len()));
    out.extend_from_slice(header.as_bytes());
    out.append(&mut body);
    out
}

fn insert_json_stale_notice(bytes: Vec<u8>, notice: &str) -> Vec<u8> {
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return bytes;
    };
    let Some(object) = value.as_object_mut() else {
        return bytes;
    };
    object.insert(
        "staleNotice".to_owned(),
        serde_json::Value::String(notice.to_owned()),
    );
    serde_json::to_vec(&value).unwrap_or(bytes)
}

#[cfg(test)]
mod tests;
