//! Stdin command handling (`prompt`, `interrupt`, `permission_reply`, `close`).

use std::io::Write;

use super::protocol::{emit_ack, emit_error, parse_stdin_command};
use super::{ActiveTurn, BidiSession, PermissionDecision, StdinCommand, StdinFrame};
use crate::run::{ProgressBound, RunError};
use crate::ApiClientError;

impl<O: Write, E: Write> BidiSession<'_, O, E> {
    async fn handle_stdin_closed(&mut self) -> Result<(), RunError> {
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
            self.settle_if_inactive(None).await?;
        }
        Ok(())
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
        self.settle_if_inactive(None).await?;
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
        let Ok(permission) = grapt_client::api::route::permission(&request_id) else {
            return emit_error(
                self.output,
                id.as_deref(),
                "invalid_permission_id",
                "permission request_id is invalid",
            );
        };
        match self
            .runner
            .client
            .reply_permission(
                self.session,
                &permission,
                decision.as_wire(),
                message.as_deref(),
            )
            .await
        {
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
}
