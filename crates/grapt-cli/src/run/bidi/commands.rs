//! Stdin command handling (`prompt`, `interrupt`, `permission_reply`, `close`).

use std::io::Write;

use super::protocol::{emit_ack, emit_error, parse_stdin_command};
use super::{
    ActiveTurn, BidiSession, BufferedFrame, BufferedKind, ObserverRead, PermissionDecision,
    StdinCommand, StdinFrame,
};
use crate::run::{ProgressBound, RunError};
use crate::{ApiClientError, AutoReply};

impl<O: Write, E: Write> BidiSession<'_, O, E> {
    async fn handle_eof_without_settle(&mut self) -> Result<(), RunError> {
        let unexpected_eof = !self.closing;
        self.stdin_closed = true;
        self.closing = true;
        if self.active_turn.is_some() {
            let already_interrupted = self
                .active_turn
                .as_ref()
                .is_some_and(|turn| turn.interrupt_requested);
            if !already_interrupted && (unexpected_eof || self.has_unanswered_pending_permission())
            {
                self.interrupt_active_turn().await?;
            }
        }
        Ok(())
    }

    async fn handle_stdin_closed(&mut self) -> Result<(), RunError> {
        self.handle_eof_without_settle().await?;
        if self.active_turn.is_some() {
            self.settle_if_inactive(None).await?;
        }
        Ok(())
    }

    fn push_buffered(&mut self, frame: Option<StdinFrame>, kind: BufferedKind) {
        self.buffered_frames
            .push_back(BufferedFrame { frame, kind });
    }

    /// Process a stdin frame that arrived while an observer read or permission
    /// reply was waiting.
    ///
    /// Frames queued in `buffered_frames` are tagged with [`BufferedKind`]:
    /// `defer_control()` triggers on `preparing_prompt` or any buffered `Prompt`
    /// or `Other` frame (anything except `BufferedKind::Permission`) so later
    /// control frames keep strict FIFO order behind them; `Permission` replies
    /// queued while another permission reply is in flight do not block
    /// `interrupt`/`close`/EOF and are drained from the front once the in-flight
    /// permission reply finishes.
    pub(super) async fn handle_stdin_while_waiting(
        &mut self,
        frame: Option<StdinFrame>,
    ) -> Result<(), RunError> {
        let Some(frame) = frame else {
            self.rx_eof = true;
            if self.defer_control() {
                self.push_buffered(None, BufferedKind::Other);
                return Ok(());
            }
            return self.handle_eof_without_settle().await;
        };
        match frame {
            StdinFrame::IoError(kind) => {
                if self.defer_control() {
                    self.push_buffered(Some(StdinFrame::IoError(kind)), BufferedKind::Other);
                    return Ok(());
                }
                emit_error(
                    self.output,
                    None,
                    "stdin_io_error",
                    &format!("stdin read failed: {kind:?}"),
                )?;
                self.handle_eof_without_settle().await
            }
            StdinFrame::Oversized { max_bytes } => {
                if self.defer_control() {
                    self.push_buffered(
                        Some(StdinFrame::Oversized { max_bytes }),
                        BufferedKind::Other,
                    );
                    return Ok(());
                }
                emit_error(
                    self.output,
                    None,
                    "line_too_large",
                    &format!("stdin line exceeded {max_bytes}-byte bound"),
                )
            }
            StdinFrame::Line(bytes) => match parse_stdin_command(&bytes) {
                Ok(None) => Ok(()),
                Err(error) => {
                    if self.defer_control() {
                        self.push_buffered(Some(StdinFrame::Line(bytes)), BufferedKind::Other);
                        return Ok(());
                    }
                    emit_error(self.output, error.id.as_deref(), error.code, &error.message)
                }
                Ok(Some(StdinCommand::Interrupt { id })) if !self.defer_control() => {
                    self.handle_interrupt(id).await
                }
                Ok(Some(StdinCommand::Permission {
                    id,
                    request_id,
                    decision,
                    message,
                })) if !self.defer_control() && !self.in_permission_reply => {
                    Box::pin(self.handle_permission(id, request_id, decision, message)).await
                }
                Ok(Some(StdinCommand::Close { id })) if !self.defer_control() => {
                    self.closing = true;
                    emit_ack(self.output, id.as_deref(), "close", None, None)?;
                    if self.active_turn.is_some() {
                        self.maybe_interrupt_blocked_close().await?;
                    }
                    Ok(())
                }
                Ok(Some(StdinCommand::Prompt { .. })) => {
                    self.push_buffered(Some(StdinFrame::Line(bytes)), BufferedKind::Prompt);
                    Ok(())
                }
                Ok(Some(StdinCommand::Permission { .. })) => {
                    self.push_buffered(Some(StdinFrame::Line(bytes)), BufferedKind::Permission);
                    Ok(())
                }
                Ok(Some(StdinCommand::Interrupt { .. } | StdinCommand::Close { .. })) => {
                    self.push_buffered(Some(StdinFrame::Line(bytes)), BufferedKind::Other);
                    Ok(())
                }
            },
        }
    }

    pub(super) async fn handle_stdin_event(
        &mut self,
        frame: Option<StdinFrame>,
    ) -> Result<(), RunError> {
        let Some(frame) = frame else {
            return self.handle_stdin_closed().await;
        };
        let line = match frame {
            StdinFrame::Line(bytes) => bytes,
            StdinFrame::Oversized { max_bytes } => {
                return emit_error(
                    self.output,
                    None,
                    "line_too_large",
                    &format!("stdin line exceeded {max_bytes}-byte bound"),
                );
            }
            StdinFrame::IoError(kind) => {
                emit_error(
                    self.output,
                    None,
                    "stdin_io_error",
                    &format!("stdin read failed: {kind:?}"),
                )?;
                return self.handle_stdin_closed().await;
            }
        };
        let command = match parse_stdin_command(&line) {
            Ok(Some(command)) => command,
            Ok(None) => return Ok(()),
            Err(error) => {
                return emit_error(self.output, error.id.as_deref(), error.code, &error.message);
            }
        };
        match command {
            StdinCommand::Prompt { id, text } => self.handle_prompt(id, text).await,
            StdinCommand::Interrupt { id } => self.handle_interrupt(id).await,
            StdinCommand::Permission {
                id,
                request_id,
                decision,
                message,
            } => {
                self.handle_permission(id, request_id, decision, message)
                    .await
            }
            StdinCommand::Close { id } => {
                self.closing = true;
                emit_ack(self.output, id.as_deref(), "close", None, None)?;
                if self.active_turn.is_some() {
                    let _ = self.sync_durable(false).await?;
                    self.maybe_interrupt_blocked_close().await?;
                    self.settle_if_inactive(None).await?;
                }
                Ok(())
            }
        }
    }

    async fn handle_prompt(&mut self, id: Option<String>, text: String) -> Result<(), RunError> {
        if self.closing {
            return emit_error(
                self.output,
                id.as_deref(),
                "closing",
                "session is closing; no new prompts accepted",
            );
        }
        if text.trim().is_empty() {
            return emit_error(
                self.output,
                id.as_deref(),
                "invalid_prompt",
                "prompt text must not be empty",
            );
        }
        let was_preparing = std::mem::replace(&mut self.preparing_prompt, true);
        let settled = self.settle_if_inactive(None).await;
        self.preparing_prompt = was_preparing;
        settled?;
        if self.active_turn.is_some() {
            return emit_error(
                self.output,
                id.as_deref(),
                "turn_active",
                "a turn is already active; wait for turn_complete or send interrupt",
            );
        }
        match self.runner.client.prompt(self.session, text).await {
            Ok(accepted) => {
                let admitted_message_id = accepted.data().get().id().get().as_inner().to_string();
                let queued_reason = accepted
                    .queued()
                    .as_present()
                    .map(|queued| queued.reason().get().as_str().to_owned());
                self.messages
                    .begin(accepted.data().get().time_created().get().as_f64());
                self.output.reset_stdout_window();
                self.reconnects = ProgressBound::default();
                self.active_turn = Some(ActiveTurn {
                    admitted_message_id,
                    interrupt_requested: false,
                    interrupt_unanswered: false,
                    queued_reason: queued_reason.clone(),
                    last_progress_at: tokio::time::Instant::now(),
                });
                emit_ack(
                    self.output,
                    id.as_deref(),
                    "prompt",
                    queued_reason.is_some().then_some(true),
                    queued_reason.as_deref(),
                )?;
                Ok(())
            }
            Err(ApiClientError::PromptBound) => emit_error(
                self.output,
                id.as_deref(),
                "prompt_too_large",
                "prompt text exceeds server bound",
            ),
            Err(error) => match error.refused_status() {
                Some(status) => emit_error(
                    self.output,
                    id.as_deref(),
                    "prompt_rejected",
                    &format!("service rejected prompt ({status})"),
                ),
                None => Err(RunError::Api(error)),
            },
        }
    }

    async fn handle_interrupt(&mut self, id: Option<String>) -> Result<(), RunError> {
        match self.runner.client.interrupt(self.session).await {
            Ok(()) => {
                if let Some(turn) = self.active_turn.as_mut() {
                    turn.interrupt_requested = true;
                }
                emit_ack(self.output, id.as_deref(), "interrupt", None, None)
            }
            // The turn goes on and the client may ask again; the next durable
            // read decides whether the service is gone.
            Err(error @ (ApiClientError::Transport(_) | ApiClientError::Local(_))) => emit_error(
                self.output,
                id.as_deref(),
                "interrupt_unanswered",
                &format!("service did not answer the interrupt: {error}"),
            ),
            Err(error) => match error.refused_status() {
                Some(status) => emit_error(
                    self.output,
                    id.as_deref(),
                    "interrupt_rejected",
                    &format!("service rejected interrupt ({status})"),
                ),
                None => Err(RunError::Api(error)),
            },
        }
    }

    async fn handle_permission(
        &mut self,
        id: Option<String>,
        request_id: String,
        decision: PermissionDecision,
        message: Option<String>,
    ) -> Result<(), RunError> {
        let was_in_permission = std::mem::replace(&mut self.in_permission_reply, true);
        let mut result = self
            .send_permission_reply(id, request_id, decision, message)
            .await;
        while result.is_ok()
            && !was_in_permission
            && matches!(
                self.buffered_frames.front(),
                Some(entry) if entry.kind == BufferedKind::Permission
            )
        {
            let Some(BufferedFrame {
                frame: Some(StdinFrame::Line(bytes)),
                ..
            }) = self.buffered_frames.pop_front()
            else {
                continue;
            };
            if let Ok(Some(StdinCommand::Permission {
                id,
                request_id,
                decision,
                message,
            })) = parse_stdin_command(&bytes)
            {
                result = self
                    .send_permission_reply(id, request_id, decision, message)
                    .await;
            }
        }
        self.in_permission_reply = was_in_permission;
        result
    }

    async fn send_permission_reply(
        &mut self,
        id: Option<String>,
        request_id: String,
        decision: PermissionDecision,
        message: Option<String>,
    ) -> Result<(), RunError> {
        let Ok(permission) = grapt_client::api::route::permission(&request_id) else {
            return emit_error(
                self.output,
                id.as_deref(),
                "invalid_permission_id",
                "permission request_id is invalid",
            );
        };
        self.permission_reply_epoch = self.permission_reply_epoch.saturating_add(1);
        let runner = self.runner;
        let session = self.session;
        let wire = decision.as_wire();
        let reply = match self
            .await_observer(false, async {
                Ok(runner
                    .client
                    .reply_permission(session, &permission, wire, message.as_deref())
                    .await)
            })
            .await?
        {
            ObserverRead::Ready(reply) => reply,
            ObserverRead::IdleClosed => return Ok(()),
        };
        match reply {
            Ok(()) => emit_ack(self.output, id.as_deref(), "permission", None, None),
            Err(error) => match error.refused_status() {
                Some(status) => emit_error(
                    self.output,
                    id.as_deref(),
                    "permission_rejected",
                    &format!("service rejected permission reply ({status})"),
                ),
                None => Err(RunError::Api(error)),
            },
        }
    }

    pub(super) async fn sync_permissions(
        &mut self,
        allow_idle_close: bool,
    ) -> Result<ObserverRead<bool>, RunError> {
        let runner = self.runner;
        let session = self.session;
        let epoch_before = self.permission_reply_epoch;
        let permissions = match self
            .await_observer(allow_idle_close, async {
                runner
                    .client
                    .session_permissions(session)
                    .await
                    .map_err(RunError::from)
            })
            .await?
        {
            ObserverRead::Ready(permissions) => permissions,
            ObserverRead::IdleClosed => return Ok(ObserverRead::IdleClosed),
        };
        self.permissions_synced_epoch = self.permissions_synced_epoch.max(epoch_before);
        let canonical = serde_json::to_vec(&permissions).map_err(|_| ApiClientError::Encode)?;
        if self.permissions.last.as_ref() == Some(&canonical) {
            return Ok(ObserverRead::Ready(false));
        }
        if !permissions.data().get().as_slice().is_empty() {
            crate::run::progress(
                self.output,
                &permissions,
                &format!("pending permissions for {}", self.session),
            )?;
            if self.runner.auto != AutoReply::Off {
                let plan = self.runner.plan_auto_replies(&permissions)?;
                for permission in plan.approved {
                    let reply = match self
                        .await_observer(false, async {
                            Ok(runner
                                .client
                                .reply_permission(session, &permission, "once", None)
                                .await)
                        })
                        .await?
                    {
                        ObserverRead::Ready(reply) => reply,
                        ObserverRead::IdleClosed => return Ok(ObserverRead::IdleClosed),
                    };
                    let _ = crate::run::observe::settled(reply)?;
                }
                let mut first = None;
                for (permission, request, refusal) in plan.rejected {
                    let reply = match self
                        .await_observer(false, async {
                            Ok(runner
                                .client
                                .reply_permission(session, &permission, "reject", Some(&refusal))
                                .await)
                        })
                        .await?
                    {
                        ObserverRead::Ready(reply) => reply,
                        ObserverRead::IdleClosed => return Ok(ObserverRead::IdleClosed),
                    };
                    if crate::run::observe::settled(reply)?
                        == crate::run::observe::Settled::ByThisReply
                    {
                        self.output.diagnostic(&refusal)?;
                        first.get_or_insert(request);
                    }
                }
                self.permissions.refused = self.permissions.refused.take().or(first);
            }
        }
        self.permissions.last = Some(canonical);
        Ok(ObserverRead::Ready(true))
    }

    pub(super) fn has_unanswered_pending_permission(&self) -> bool {
        !self.in_permission_reply
            && self.permissions_synced_epoch == self.permission_reply_epoch
            && self.runner.auto == AutoReply::Off
            && has_pending_permission(&self.permissions.last)
    }
}

fn has_pending_permission(last_permissions: &Option<Vec<u8>>) -> bool {
    let Some(canonical) = last_permissions.as_ref() else {
        return false;
    };
    let Ok(rows) = serde_json::from_slice::<serde_json::Value>(canonical) else {
        return false;
    };
    rows["data"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|row| row["status"] == "pending")
}
