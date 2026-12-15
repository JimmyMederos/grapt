//! Framed host-worker protocol exchange and nested tool call dispatch.

use std::sync::Arc;

use grapt_runtime::BoundedToolInput;
use grapt_store::artifact::{ArtifactStore, FilesystemArtifactStore, ReadBudget};
use grapt_store::OsRandomIds;
use grapt_tools::codemode::{
    self, ExecuteRequest, GuestResult, HostFailure, HostReply, HostResult, WorkerMessage,
};
use grapt_types::{IdAuthority, ToolCallId, ToolFailureReason, ToolTerminalOutcome};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::task::JoinSet;

pub(super) type Jobs = Arc<tokio::sync::Mutex<JoinSet<HostCompletion>>>;

pub(super) struct HostCompletion {
    reply: HostReply,
    files: usize,
    bytes: u64,
}

pub(super) async fn exchange(
    request: &ExecuteRequest,
    nested: &grapt_runtime::NestedTools,
    ids: &OsRandomIds,
    store: &Arc<FilesystemArtifactStore>,
    jobs: &Jobs,
    startup: &grapt_extensions::mcp::nested_startup::NestedStartups,
    pipes: (&mut ChildStdin, &mut ChildStdout),
) -> Result<GuestResult, ToolFailureReason> {
    let (input, output) = pipes;
    write(input, request).await?;
    pump_replies(input, async move |replies| {
        exchange_calls(
            request,
            nested,
            ids,
            store,
            jobs,
            startup,
            (replies, output),
        )
        .await
    })
    .await
}

async fn pump_replies<T>(
    input: &mut (impl AsyncWrite + Unpin),
    exchange: impl AsyncFnOnce(tokio::sync::mpsc::Sender<HostReply>) -> Result<T, ToolFailureReason>,
) -> Result<T, ToolFailureReason> {
    // The worker emits a batch of calls before reading replies. A full stdin
    // pipe must never block the reader that frees space in its stdout pipe.
    let (replies, mut outgoing) = tokio::sync::mpsc::channel(codemode::IN_FLIGHT);
    let writing = async {
        while let Some(reply) = outgoing.recv().await {
            write(input, &reply).await?;
        }
        Ok(())
    };
    let (result, ()) = tokio::try_join!(exchange(replies), writing)?;
    Ok(result)
}

async fn exchange_calls(
    request: &ExecuteRequest,
    nested: &grapt_runtime::NestedTools,
    ids: &OsRandomIds,
    store: &Arc<FilesystemArtifactStore>,
    jobs: &Jobs,
    startup: &grapt_extensions::mcp::nested_startup::NestedStartups,
    pipes: (tokio::sync::mpsc::Sender<HostReply>, &mut ChildStdout),
) -> Result<GuestResult, ToolFailureReason> {
    let (replies, output) = pipes;
    let mut children = jobs.lock().await;
    let mut seen = std::collections::BTreeSet::new();
    let (mut files, mut bytes) = (0usize, 0u64);
    loop {
        // Retain an in-progress framed read while child completions are sent;
        // cancelling read_exact midway would lose the frame boundary.
        let reading = read(output);
        tokio::pin!(reading);
        let message = loop {
            tokio::select! {
                message = &mut reading => break message?,
                result = children.join_next(), if !children.is_empty() => {
                    let reply = result.ok_or(ToolFailureReason::EffectUnknown)?
                        .map_err(|_| ToolFailureReason::EffectUnknown)?;
                    files = files.saturating_add(reply.files);
                    bytes = bytes.saturating_add(reply.bytes);
                    if files > 32 || bytes > 512 * 1024 { return Err(ToolFailureReason::CaptureFailed); }
                    replies.try_send(reply.reply).map_err(|_| ToolFailureReason::EffectUnknown)?;
                }
            }
        };
        match message {
            WorkerMessage::Finished { result } => {
                if !children.is_empty() {
                    return Err(ToolFailureReason::EffectUnknown);
                }
                return Ok(result);
            }
            WorkerMessage::Call { call } => {
                if !admit_call(request, &call, children.len(), &mut seen) {
                    return Err(ToolFailureReason::EffectUnknown);
                }
                let bytes = codemode::bounded_json(&call.arguments, codemode::ARGUMENT_BYTES)
                    .map_err(|_| ToolFailureReason::EffectFailed)?;
                let schema = request
                    .tools
                    .iter()
                    .find(|tool| tool.name == call.tool)
                    .ok_or(ToolFailureReason::EffectUnknown)?;
                if let Err(error) =
                    crate::tools::schema::validate(&schema.input_schema.to_string(), &bytes)
                {
                    replies
                        .try_send(HostReply {
                            ordinal: call.ordinal,
                            result: HostResult::Failed {
                                reason: HostFailure::InvalidArguments,
                                message: codemode::bounded_detail(&format!(
                                    "tool input does not match its published schema: {error}"
                                )),
                            },
                        })
                        .map_err(|_| ToolFailureReason::EffectUnknown)?;
                    continue;
                }
                let child = ToolCallId::new(format!("call_{}", ids.mint().as_str()))
                    .ok_or(ToolFailureReason::EffectFailed)?;
                let bounded =
                    BoundedToolInput::new(bytes).map_err(|_| ToolFailureReason::EffectFailed)?;
                let nested = nested.clone();
                let store = Arc::clone(store);
                let running = startup
                    .observe(async move {
                        let (result, files, bytes) =
                            match nested.call(child, call.tool, call.catalog, bounded).await {
                                Ok(outcome) => host_result(outcome, &store),
                                Err(_) => (
                                    HostResult::Failed {
                                        reason: HostFailure::ResultUnknown,
                                        message: None,
                                    },
                                    0,
                                    0,
                                ),
                            };
                        HostCompletion {
                            reply: HostReply {
                                ordinal: call.ordinal,
                                result,
                            },
                            files,
                            bytes,
                        }
                    })
                    .map_err(|_| ToolFailureReason::EffectFailed)?;
                children.spawn(running);
            }
        }
    }
}

fn admit_call(
    request: &ExecuteRequest,
    call: &codemode::HostCall,
    in_flight: usize,
    seen: &mut std::collections::BTreeSet<u16>,
) -> bool {
    call.catalog == request.catalog
        && request.tools.iter().any(|tool| tool.name == call.tool)
        && call.arguments.is_object()
        && in_flight < codemode::IN_FLIGHT
        && seen.len() < codemode::HOST_CALLS
        && seen.insert(call.ordinal)
}

fn host_result(
    outcome: ToolTerminalOutcome,
    store: &FilesystemArtifactStore,
) -> (HostResult, usize, u64) {
    let message = match &outcome {
        ToolTerminalOutcome::Failed {
            detail: Some(detail),
            ..
        } => failure_text(detail, store),
        _ => None,
    };
    let result = match outcome {
        ToolTerminalOutcome::Completed {
            output: Some(output),
        } => read_machine(&output, store),
        ToolTerminalOutcome::Completed { output: None } => Ok((serde_json::Value::Null, 0, 0)),
        ToolTerminalOutcome::Failed {
            reason: ToolFailureReason::ApprovalUnavailable,
            ..
        } => Err(HostFailure::ApprovalUnavailable),
        ToolTerminalOutcome::Failed {
            reason: ToolFailureReason::AuthorityUnavailable,
            ..
        } => Err(HostFailure::AuthorityUnavailable),
        ToolTerminalOutcome::Failed {
            reason: ToolFailureReason::EffectUnknown,
            ..
        } => Err(message
            .as_deref()
            .and_then(crate::tools::mcp_failure::nested)
            .unwrap_or(HostFailure::ResultUnknown)),
        ToolTerminalOutcome::ResultMissing => Err(HostFailure::ResultUnknown),
        ToolTerminalOutcome::Failed { .. } => Err(message
            .as_deref()
            .and_then(crate::tools::mcp_failure::nested)
            .unwrap_or(HostFailure::EffectFailed)),
        ToolTerminalOutcome::Cancelled { .. } => Err(HostFailure::Cancelled),
    };
    match result {
        Ok((value, files, bytes)) => (HostResult::Completed { value }, files, bytes),
        Err(reason) => (HostResult::Failed { reason, message }, 0, 0),
    }
}

/// A nested tool's captured failure text, at most [`codemode::DETAIL_BYTES`].
fn failure_text(
    detail: &grapt_types::ToolTerminalArtifact,
    store: &FilesystemArtifactStore,
) -> Option<String> {
    // Verify one complete artifact chunk before selecting the guest prefix.
    let budget = ReadBudget::new(65_536)?;
    let page = store.fetch(detail.reference(), 0, budget).ok()?;
    codemode::bounded_detail(&String::from_utf8_lossy(page.bytes()))
}

fn read_machine(
    output: &grapt_types::ToolTerminalArtifact,
    store: &FilesystemArtifactStore,
) -> Result<(serde_json::Value, usize, u64), HostFailure> {
    if !output.disposition().is_complete()
        || output.reference().length() > codemode::ARGUMENT_BYTES as u64
    {
        return Err(HostFailure::EffectFailed);
    }
    let budget =
        ReadBudget::new(codemode::ARGUMENT_BYTES as u64).ok_or(HostFailure::EffectFailed)?;
    let mut bytes = Vec::new();
    let mut offset = 0;
    loop {
        let page = store
            .fetch(output.reference(), offset, budget)
            .map_err(|_| HostFailure::EffectFailed)?;
        if bytes.len().saturating_add(page.bytes().len()) > codemode::ARGUMENT_BYTES {
            return Err(HostFailure::EffectFailed);
        }
        bytes.extend_from_slice(page.bytes());
        match page.next_offset() {
            Some(next) if next > offset => offset = next,
            None => break,
            _ => return Err(HostFailure::EffectFailed),
        }
    }
    let envelope: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| HostFailure::EffectFailed)?;
    let files = envelope
        .get("artifacts")
        .and_then(serde_json::Value::as_array)
        .ok_or(HostFailure::EffectFailed)?;
    let mut total = 0u64;
    for file in files {
        let length = file
            .get("length")
            .and_then(serde_json::Value::as_u64)
            .ok_or(HostFailure::EffectFailed)?;
        if length > 64 * 1024 {
            return Err(HostFailure::EffectFailed);
        }
        total = total.saturating_add(length);
    }
    if files.len() > 32 || total > 512 * 1024 {
        return Err(HostFailure::EffectFailed);
    }
    let value = envelope
        .get("value")
        .cloned()
        .ok_or(HostFailure::EffectFailed)?;
    Ok((value, files.len(), total))
}

async fn read<R: AsyncRead + Unpin>(reader: &mut R) -> Result<WorkerMessage, ToolFailureReason> {
    let mut prefix = [0; 4];
    reader
        .read_exact(&mut prefix)
        .await
        .map_err(|_| ToolFailureReason::EffectUnknown)?;
    let length = u32::from_le_bytes(prefix) as usize;
    if length == 0 || length > codemode::FRAME_BYTES {
        return Err(ToolFailureReason::EffectFailed);
    }
    let mut bytes = vec![0; length];
    reader
        .read_exact(&mut bytes)
        .await
        .map_err(|_| ToolFailureReason::EffectUnknown)?;
    serde_json::from_slice(&bytes).map_err(|_| ToolFailureReason::EffectFailed)
}

async fn write<W: AsyncWrite + Unpin, T: serde::Serialize>(
    writer: &mut W,
    value: &T,
) -> Result<(), ToolFailureReason> {
    let bytes = codemode::bounded_json(value, codemode::FRAME_BYTES)
        .map_err(|_| ToolFailureReason::EffectFailed)?;
    let length = u32::try_from(bytes.len()).map_err(|_| ToolFailureReason::EffectFailed)?;
    writer
        .write_all(&length.to_le_bytes())
        .await
        .map_err(|_| ToolFailureReason::EffectUnknown)?;
    writer
        .write_all(&bytes)
        .await
        .map_err(|_| ToolFailureReason::EffectUnknown)?;
    writer
        .flush()
        .await
        .map_err(|_| ToolFailureReason::EffectUnknown)
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    #[cfg(unix)]
    use std::time::Duration;

    #[cfg(unix)]
    #[tokio::test]
    async fn worker_pumps_over_one_mib_across_two_os_pipes() -> Result<(), String> {
        use tokio::net::unix::pipe;
        let request = ExecuteRequest {
            code: r#"
                const blob = "a".repeat(128000);
                const calls = Array.from({length: 8}, () => tools.echo({blob}));
                const results = await Promise.all(calls);
                return results[0].length + results.length;
            "#
            .to_owned(),
            catalog: grapt_types::ToolSchemaVersion::new("catalog-1").ok_or("catalog")?,
            tools: vec![codemode::CatalogTool {
                output_schema: None,
                name: grapt_types::ToolDefinitionId::new("echo").ok_or("tool")?,
                description: String::new(),
                input_schema: serde_json::json!({"type":"object"}),
            }],
        };
        let (mut host_input, worker_input) = pipe::pipe().map_err(|error| error.to_string())?;
        let (worker_output, mut host_output) = pipe::pipe().map_err(|error| error.to_string())?;
        let input = worker_input
            .into_blocking_fd()
            .map_err(|error| error.to_string())?;
        let output = worker_output
            .into_blocking_fd()
            .map_err(|error| error.to_string())?;
        let worker = tokio::task::spawn_blocking(move || {
            codemode::run_worker(
                &mut std::fs::File::from(input),
                &mut std::fs::File::from(output),
            )
        });
        let outcome = tokio::time::timeout(Duration::from_secs(5), async {
            write(&mut host_input, &request).await?;
            pump_replies(&mut host_input, async |replies| {
                let mut input_bytes = 0;
                for ordinal in 0..8 {
                    let WorkerMessage::Call { call } = read(&mut host_output).await? else {
                        return Err(ToolFailureReason::EffectUnknown);
                    };
                    assert_eq!(call.ordinal, ordinal);
                    input_bytes += call.arguments["blob"].as_str().map_or(0, str::len);
                    let response = if ordinal == 0 {
                        "b".repeat(200000)
                    } else {
                        String::new()
                    };
                    replies
                        .try_send(HostReply {
                            ordinal,
                            result: HostResult::Completed {
                                value: response.into(),
                            },
                        })
                        .map_err(|_| ToolFailureReason::EffectUnknown)?;
                }
                assert_eq!(input_bytes, 8 * 128000);
                assert!(input_bytes + 200000 > 1024 * 1024);
                read(&mut host_output).await
            })
            .await
        })
        .await;
        // Close the endpoints before joining, including after a timed-out exchange.
        drop(host_input);
        drop(host_output);
        let worker_result = worker.await.map_err(|error| error.to_string())?;
        let finished = outcome
            .map_err(|error| error.to_string())?
            .map_err(|reason| format!("exchange failed: {reason:?}"))?;
        worker_result.map_err(|error| error.to_string())?;
        assert!(matches!(finished, WorkerMessage::Finished {
            result: GuestResult::Completed { value: Some(value) }
        } if value == serde_json::json!(200008)));
        Ok(())
    }

    #[test]
    fn worker_calls_require_exact_catalog_name_shape_and_remaining_capacity() -> Result<(), String>
    {
        let tool = grapt_types::ToolDefinitionId::new("echo").ok_or("tool")?;
        let catalog = grapt_types::ToolSchemaVersion::new("catalog-1").ok_or("catalog")?;
        let request = ExecuteRequest {
            code: String::new(),
            catalog: catalog.clone(),
            tools: vec![codemode::CatalogTool {
                output_schema: None,
                name: tool.clone(),
                description: String::new(),
                input_schema: serde_json::json!({"type":"object"}),
            }],
        };
        let call = codemode::HostCall {
            ordinal: 0,
            catalog,
            tool,
            arguments: serde_json::json!({}),
        };
        let mut seen = std::collections::BTreeSet::new();
        assert!(admit_call(&request, &call, 7, &mut seen));
        assert!(
            !admit_call(&request, &call, 0, &mut seen),
            "duplicate ordinal replayed"
        );
        for invalid in [
            codemode::HostCall {
                catalog: grapt_types::ToolSchemaVersion::new("stale").ok_or("stale")?,
                ..call.clone()
            },
            codemode::HostCall {
                tool: grapt_types::ToolDefinitionId::new("foreign").ok_or("foreign")?,
                ..call.clone()
            },
            codemode::HostCall {
                arguments: serde_json::json!([]),
                ..call.clone()
            },
        ] {
            let mut fresh = std::collections::BTreeSet::new();
            assert!(!admit_call(&request, &invalid, 0, &mut fresh));
            assert!(fresh.is_empty(), "refused call consumed an ordinal");
        }
        assert!(!admit_call(
            &request,
            &call,
            8,
            &mut std::collections::BTreeSet::new()
        ));
        let mut full: std::collections::BTreeSet<_> = (1..=64).collect();
        assert!(!admit_call(&request, &call, 0, &mut full));
        assert_eq!(full.len(), 64);
        Ok(())
    }
}

#[cfg(test)]
mod failure_tests {
    use super::*;

    #[test]
    fn tool01a_guest_detail_follows_the_typed_cause() {
        use codemode::GuestFailure;
        for (reason, detail, expected) in [
            (
                GuestFailure::GuestError,
                Some("Error: boom"),
                "CodeMode execution failed: GuestError: Error: boom",
            ),
            (
                GuestFailure::JobLimit,
                None,
                "CodeMode execution failed: JobLimit",
            ),
            (
                GuestFailure::GuestError,
                Some(" \u{7} "),
                "CodeMode execution failed: GuestError",
            ),
        ] {
            let captured = crate::tools::codemode_failure::capture(reason, None, detail);
            assert!(captured.starts_with("CodeMode cause: "));
            assert!(captured.ends_with(expected));
        }
    }

    #[test]
    fn tool01a_a_nested_failure_hands_its_captured_text_to_the_guest() -> Result<(), String> {
        let root = std::env::temp_dir().join(format!(
            "grapt-tool01a-nested-detail-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = FilesystemArtifactStore::open(
            root.join("artifacts"),
            b"tool01a-nested-detail".to_vec(),
            Box::new(grapt_store::SystemClock),
        )
        .map_err(|error| error.to_string())?;
        let outcome = crate::tools::failure_detail::captured_failure(
            &store,
            ToolFailureReason::EffectFailed,
            &format!("permission denied: {}", "y".repeat(8 * 1024)),
        );
        let (result, files, bytes) = host_result(outcome, &store);
        assert_eq!((files, bytes), (0, 0));
        match result {
            HostResult::Failed {
                reason: HostFailure::EffectFailed,
                message: Some(message),
            } => {
                assert!(message.starts_with("permission denied: yyy"));
                assert!(message.len() <= codemode::DETAIL_BYTES);
            }
            other => return Err(format!("nested failure lost its text: {other:?}")),
        }
        for cause in [
            HostFailure::McpProtocol,
            HostFailure::ProducerVersionRefused,
        ] {
            let outcome = crate::tools::failure_detail::captured_failure(
                &store,
                ToolFailureReason::EffectUnknown,
                &crate::tools::codemode::mcp_failure::capture(
                    cause,
                    "PRIVATE_PROTOCOL_TOKEN",
                    true,
                ),
            );
            let (result, _, _) = host_result(outcome, &store);
            assert!(matches!(result, HostResult::Failed { reason, .. } if reason == cause));
        }
        let (result, _, _) = host_result(
            ToolTerminalOutcome::Failed {
                reason: ToolFailureReason::EffectFailed,
                detail: None,
            },
            &store,
        );
        assert!(matches!(
            result,
            HostResult::Failed {
                reason: HostFailure::EffectFailed,
                message: None
            }
        ));
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }
}
