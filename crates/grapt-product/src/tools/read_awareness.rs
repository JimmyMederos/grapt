//! Execution-time duplicate-read pointer receipts and stale-file awareness.
//!
//! Runs strictly AFTER tool authorization, workspace containment, and private
//! path checks inside `Dispatch`, so a denied or revoked file NEVER receives a
//! cached pointer receipt.

use std::io::Read as _;
use std::path::{Path, PathBuf};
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
        if let Some(action) = evaluate_read(&root, ctx.store, ctx.session, &expected, input).await {
            match action {
                ReadAction::PointerReceipt(bytes) => {
                    return Ok(documents::ReadOutput::Text(bytes));
                }
                ReadAction::FreshWithStaleNotice(notice) => {
                    let output = run_read_blocking(root, expected, input_clone).await?;
                    return Ok(match output {
                        documents::ReadOutput::Text(bytes) => {
                            documents::ReadOutput::Text(prepend_bytes(&notice, bytes))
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
    private: &PrivatePaths,
    input: &BoundedToolInput,
) -> Result<Vec<u8>, mcp_call::EffectFailure> {
    let stale_notice = if !ctx.machine_output {
        match evaluate_read_lines(
            &ctx.workspace.root,
            ctx.store,
            ctx.session,
            target_path,
            input,
        )
        .await
        {
            Some(ReadAction::PointerReceipt(bytes)) => return Ok(bytes),
            Some(ReadAction::FreshWithStaleNotice(notice)) => Some(notice),
            Some(ReadAction::FreshPlain) | None => None,
        }
    } else {
        None
    };
    let bytes = coding::run(&ctx.workspace.root, private, expected, input).map_err(|error| {
        mcp_call::EffectFailure::from_source(ToolFailureReason::EffectFailed, error)
    })?;
    Ok(match stale_notice {
        Some(notice) => prepend_bytes(&notice, bytes),
        None => bytes,
    })
}

/// Compute an optional leading stale-file notice before an authorized `edit`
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
    let target =
        paths::resolve_existing_allowing_external(&ctx.workspace.root, &args.path, true).ok()?;
    if target != expected {
        return None;
    }
    let root = ctx.workspace.root.clone();
    let expected_owned = expected.to_path_buf();
    let (on_disk_sha256, _) =
        tokio::task::spawn_blocking(move || probe_regular_text_sha256(&root, &expected_owned))
            .await
            .ok()??;
    let state = project_state(ctx.store, ctx.session, &ctx.workspace.root).await?;
    let canonical = canonical_path_key(expected);
    let (prev_sha, prev_call, _) = state.latest_known_version(&canonical)?;
    (prev_sha != on_disk_sha256).then(|| format_stale_notice(&args.path, prev_call))
}

/// Attach a pre-computed stale-file notice to a successful edit receipt.
pub(super) fn prepend_stale_notice(
    result: Result<Vec<u8>, mcp_call::EffectFailure>,
    notice: Option<String>,
) -> Result<Vec<u8>, mcp_call::EffectFailure> {
    match (result, notice) {
        (Ok(bytes), Some(notice)) => Ok(prepend_bytes(&notice, bytes)),
        (other, _) => other,
    }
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
) -> Option<ReadAction> {
    let args: ReadArguments = decode_tool_input(input).ok()?;
    let target = paths::resolve_existing_allowing_external(root, &args.path, false).ok()?;
    if target != expected || target.is_dir() {
        return None;
    }
    let root_owned = root.to_path_buf();
    let target_owned = target.clone();
    let (on_disk_sha256, on_disk_len) =
        tokio::task::spawn_blocking(move || probe_regular_text_sha256(&root_owned, &target_owned))
            .await
            .ok()??;
    let state = project_state(store, session, root).await?;
    let canonical = canonical_path_key(&target);
    let range = ReadRangeKey::Read {
        offset: args.offset.map_or(1, BoundedU64::get),
        limit: args
            .limit
            .map_or(read_window::DEFAULT_READ_LINES, BoundedU64::get),
    };
    Some(decide_read_action(
        &state,
        &canonical,
        &args.path,
        &range,
        &on_disk_sha256,
        on_disk_len,
        args.force.unwrap_or(false),
    ))
}

async fn evaluate_read_lines(
    root: &Path,
    store: &runtime_context::ToolStore,
    session: &SessionId,
    expected: &Path,
    input: &BoundedToolInput,
) -> Option<ReadAction> {
    let args: coding::ReadLinesArguments = decode_tool_input(input).ok()?;
    let target = paths::resolve_existing_allowing_external(root, args.path.as_str(), false).ok()?;
    if target != expected || target.is_dir() {
        return None;
    }
    let root_owned = root.to_path_buf();
    let target_owned = target.clone();
    let (on_disk_sha256, on_disk_len) =
        tokio::task::spawn_blocking(move || probe_regular_text_sha256(&root_owned, &target_owned))
            .await
            .ok()??;
    let state = project_state(store, session, root).await?;
    let canonical = canonical_path_key(&target);
    let range = ReadRangeKey::ReadLines {
        start_line: args.start_line.map_or(1, BoundedU64::get),
        start_column: args.start_column.map_or(1, BoundedU64::get),
        line_count: args.line_count.map_or(400, BoundedU64::get),
        structured: args.structured.unwrap_or(false),
    };
    Some(decide_read_action(
        &state,
        &canonical,
        args.path.as_str(),
        &range,
        &on_disk_sha256,
        on_disk_len,
        args.force.unwrap_or(false),
    ))
}

async fn project_state(
    store: &runtime_context::ToolStore,
    session: &SessionId,
    root: &Path,
) -> Option<WorkingState> {
    let artifacts = Arc::clone(&store.artifacts);
    let session = session.clone();
    let root = root.to_path_buf();
    store
        .gateway
        .read_store(move |event_store| {
            WorkingState::project(event_store, &artifacts, &session, &root)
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
    force: bool,
) -> ReadAction {
    if let Some((prev_sha, prev_call, _)) = state.latest_known_version(canonical_path) {
        if prev_sha != on_disk_sha256 {
            return ReadAction::FreshWithStaleNotice(format_stale_notice(display_path, prev_call));
        }
    }
    if !force && on_disk_len >= MIN_POINTER_RECEIPT_BYTES {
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

fn format_stale_notice(display_path: &str, prev_call: &ToolCallId) -> String {
    format!(
        "[Note: {display_path} changed on disk since call {prev_call}; showing current content]\n"
    )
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

fn prepend_bytes(prefix: &str, mut body: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::with_capacity(prefix.len().saturating_add(body.len()));
    out.extend_from_slice(prefix.as_bytes());
    out.append(&mut body);
    out
}

#[cfg(test)]
mod tests;
