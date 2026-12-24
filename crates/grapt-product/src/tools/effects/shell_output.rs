//! Bounded shell stream draining, truncation markers, and outcome rendering.

use std::sync::Arc;

use crate::background_shell::ShellExit;
use crate::process_control::{CleanupResult, ShellCleanupError};
use crate::tools::SHELL_STREAM_MAX_BYTES;
use grapt_types::RealizedEnforcement;
use tokio::io::{AsyncRead, AsyncReadExt};

impl ShellOutcome {
    pub(in crate::tools) fn exit(&self) -> ShellExit {
        match self.status.code() {
            Some(code) => ShellExit::Code(code),
            None => ShellExit::Signal(self.status.to_string()),
        }
    }
}

/// One observed exit and its bounded captures, before consumer rendering.
pub(in crate::tools) struct ShellOutcome {
    pub enforcement: RealizedEnforcement,
    pub(super) stderr_tail: Option<String>,
    pub(super) status: std::process::ExitStatus,
    pub(super) cleanup: CleanupResult,
    pub(super) out: BoundedStream,
    pub(super) err: BoundedStream,
    // Supervision is product metadata, never bytes produced by the command.
    pub(in crate::tools) notices: Vec<String>,
}

impl ShellOutcome {
    /// Model formats currently carry one text value per tool result. Keep the
    /// command text first and the oracle's status in its own final paragraph.
    pub(in crate::tools) fn model_output(self) -> Result<Vec<u8>, ShellRenderError> {
        let status = match self.status.code() {
            Some(code) => format!("Command exited with code {code}."),
            None => format!("Command terminated by signal ({}).", self.status),
        };
        let mut suffix = notice_suffix(&self.notices);
        suffix.push_str(&format!("\n\n{status}"));
        render_shell_output_with_suffix(self.out, self.err, &suffix)
    }

    /// Tool failures can publish diagnostics without changing machine refusals.
    pub(in crate::tools) fn tool_command_text(mut self) -> Result<Vec<u8>, ShellCommandTextError> {
        let stderr = self
            .stderr_tail
            .take()
            .unwrap_or_else(|| String::from_utf8_lossy(&self.err.bytes).into_owned());
        self.command_text()
            .map_err(|source| ShellCommandTextError::WithStderr {
                source: Box::new(source),
                stderr,
            })
    }

    /// Machine consumers, including command interpolation, receive command
    /// bytes before model rendering and retain their nonzero-exit refusal.
    pub(in crate::tools) fn command_text(self) -> Result<Vec<u8>, ShellCommandTextError> {
        let output = render_shell_output(self.out, self.err)?;
        let exit = (!self.status.success()).then_some(self.status);
        match (exit, self.cleanup) {
            (None, Ok(())) => Ok(output),
            (exit, Err(cleanup)) => Err(ShellCommandTextError::CleanupUnconfirmed {
                cleanup,
                exit,
                output: String::from_utf8_lossy(&output).into_owned(),
            }),
            (Some(status), Ok(())) => Err(ShellCommandTextError::NonZeroExit {
                status,
                output: String::from_utf8_lossy(&output).into_owned(),
            }),
        }
    }
}

#[derive(Default)]
pub(in crate::tools) struct BoundedStream {
    pub(in crate::tools) bytes: Vec<u8>,
    pub(in crate::tools) observed: u64,
}

#[derive(Debug, thiserror::Error)]
pub(in crate::tools) enum ShellCommandTextError {
    #[error("{0}")]
    Render(#[from] ShellRenderError),
    #[error(
        "shell cleanup unconfirmed: {cleanup}{}; captured output: {output}",
        exit.map_or(String::new(), |status| format!("; shell exited with {status}"))
    )]
    CleanupUnconfirmed {
        cleanup: Arc<ShellCleanupError>,
        exit: Option<std::process::ExitStatus>,
        output: String,
    },
    #[error("shell exited with {status}; captured output: {output}")]
    NonZeroExit {
        status: std::process::ExitStatus,
        output: String,
    },
    #[error("{source}\n[stderr]\n{stderr}")]
    WithStderr {
        #[source]
        source: Box<Self>,
        stderr: String,
    },
}

#[derive(Debug, thiserror::Error)]
pub(in crate::tools) enum ShellRenderError {
    #[error("shell retained byte count exceeds u64")]
    RetainedCount(#[source] std::num::TryFromIntError),
    #[error("shell output projection length overflowed")]
    ProjectionOverflow,
    #[error("shell output marker length overflowed")]
    MarkerOverflow,
    #[error("shell output markers exceeded the artifact bound")]
    MarkersOverBound,
    #[error("shell output could not fit its durable artifact bound")]
    OutputOverBound,
}

fn stream_marker(
    name: &str,
    stream: &BoundedStream,
    kept: usize,
) -> Result<Option<String>, ShellRenderError> {
    let kept_u64 = u64::try_from(kept).map_err(ShellRenderError::RetainedCount)?;
    if stream.observed > kept_u64 {
        return Ok(Some(shell_marker_text(name, kept, stream.observed)));
    }
    Ok(None)
}

fn shell_marker_text(name: &str, kept: usize, observed: u64) -> String {
    format!("\n[{name} output bounded: kept {kept} of {observed} observed bytes]")
}

pub(in crate::tools) fn render_shell_output(
    stdout: BoundedStream,
    stderr: BoundedStream,
) -> Result<Vec<u8>, ShellRenderError> {
    render_shell_output_with_suffix(stdout, stderr, "")
}

pub(in crate::tools) const SHELL_OUTPUT_MAX_BYTES: usize =
    grapt_provider::MAX_CODEX_TOOL_TEXT_BYTES;

pub(super) fn render_shell_output_with_suffix(
    stdout: BoundedStream,
    stderr: BoundedStream,
    suffix: &str,
) -> Result<Vec<u8>, ShellRenderError> {
    let streams = [("stdout", stdout), ("stderr", stderr)];
    let mut kept = [streams[0].1.bytes.len(), streams[1].1.bytes.len()];
    // Bound shell output itself at 1 MiB so PostToolUse hook annotations stay
    // inside `grapt_runtime::TOOL_ARTIFACT_MAX_BYTES`'s 64 KiB headroom.
    let bound = SHELL_OUTPUT_MAX_BYTES;
    let markers = [
        stream_marker(streams[0].0, &streams[0].1, kept[0])?,
        stream_marker(streams[1].0, &streams[1].1, kept[1])?,
    ];
    let total = kept
        .iter()
        .copied()
        .chain(
            markers
                .iter()
                .map(|marker| marker.as_ref().map_or(0, String::len)),
        )
        .chain(std::iter::once(suffix.len()))
        .try_fold(0usize, |sum, value| sum.checked_add(value))
        .ok_or(ShellRenderError::ProjectionOverflow)?;
    if total > bound {
        let eligible = [
            kept[0] > 0 && (markers[0].is_some() || !suffix.is_empty()),
            kept[1] > 0 && (markers[1].is_some() || !suffix.is_empty()),
        ];
        // Reserve every marker clipping could introduce before clipping once.
        // Its observed count is fixed; its kept count only shrinks, so the
        // decimal width (and therefore the final marker) cannot grow.
        let overhead = (0..streams.len())
            .map(|index| {
                if eligible[index] {
                    shell_marker_text(streams[index].0, kept[index], streams[index].1.observed)
                        .len()
                } else {
                    markers[index].as_ref().map_or(0, String::len)
                }
            })
            .chain(std::iter::once(suffix.len()))
            .try_fold(0usize, |sum, value| sum.checked_add(value))
            .ok_or(ShellRenderError::MarkerOverflow)?;
        let available = bound
            .checked_sub(overhead)
            .ok_or(ShellRenderError::MarkersOverBound)?;
        let mut overflow = kept.iter().sum::<usize>().saturating_sub(available);
        let mut remaining_streams = eligible.iter().filter(|eligible| **eligible).count();
        for index in 0..streams.len() {
            if !eligible[index] {
                continue;
            }
            let reduction = kept[index].min(overflow.div_ceil(remaining_streams));
            kept[index] -= reduction;
            overflow -= reduction;
            remaining_streams -= 1;
        }
        if overflow != 0 {
            return Err(ShellRenderError::OutputOverBound);
        }
    }
    let mut output = Vec::with_capacity(total.min(bound));
    for (index, (name, stream)) in streams.iter().enumerate() {
        output.extend_from_slice(&stream.bytes[..kept[index]]);
        if let Some(marker) = stream_marker(name, stream, kept[index])? {
            output.extend_from_slice(marker.as_bytes());
        }
    }
    output.extend_from_slice(suffix.as_bytes());
    Ok(output)
}

/// Reads to end of stream into `stream`, showing every byte to `seen`; if
/// cancelled, what was read stays.
pub(super) async fn drain_into<R: AsyncRead + Unpin>(
    mut reader: R,
    stream: &mut BoundedStream,
    mut seen: impl FnMut(&[u8]),
) -> std::io::Result<()> {
    let mut buffer = [0_u8; 8 * 1_024];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }
        seen(&buffer[..read]);
        stream.observed = stream
            .observed
            .checked_add(
                u64::try_from(read)
                    .map_err(|_| std::io::Error::other("shell stream read size exceeds u64"))?,
            )
            .ok_or_else(|| std::io::Error::other("shell observed byte count overflowed"))?;
        let remaining = SHELL_STREAM_MAX_BYTES.saturating_sub(stream.bytes.len());
        stream
            .bytes
            .extend_from_slice(&buffer[..read.min(remaining)]);
    }
}

/// Notices occupy separate model-facing paragraphs, sharing the artifact bound.
pub(super) fn notice_suffix(notices: &[String]) -> String {
    notices
        .iter()
        .map(|notice| {
            if notice.starts_with("sandbox: ") {
                format!("\n\n[{notice}]")
            } else {
                format!("\n\n[shell: {notice}]")
            }
        })
        .collect()
}
