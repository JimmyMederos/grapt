// Copyright 2025 OpenAI
// Licensed under the Apache License, Version 2.0.
// Modified by Grapt: serial channel deadline accounting, bounded nested
// requests, `-32042` URL requirements and existing form cancellation.

//! Nested server requests, human-wait pauses and `-32042` URL requirement
//! settlement for [`McpChannel`].

use std::time::Duration;

use super::{ChannelError, DisconnectError, McpChannel, ProgressObserver, ServerRequestHandler};
use crate::elicitation::FormSchemaError;
use crate::host::RequestError;
use crate::McpProtocolError;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};

struct HumanWaitPauses {
    _startup_pause: Option<crate::client::HumanWaitGuard>,
    _server_pause: Option<crate::client::HumanWaitGuard>,
    _transport_pause: Option<crate::client::HumanWaitGuard>,
    startup_wait: Option<crate::client::HumanWait>,
}

impl<R, W> McpChannel<R, W>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    pub(super) async fn dispatch_server_request(
        &mut self,
        incoming: &crate::incoming::ServerRequest,
        deadline: &mut tokio::time::Instant,
        handler: &mut Option<&mut dyn ServerRequestHandler>,
        dispatch: Option<&grapt_store::form::global::CallDispatch>,
        progress: Option<&dyn ProgressObserver>,
    ) -> Result<Option<Vec<u8>>, ChannelError> {
        let response = if incoming.method() == "ping" {
            incoming.result(self.bounds, serde_json::json!({}))
        } else if incoming.method() == "roots/list" {
            self.roots_response(incoming)
        } else if incoming.method() == "elicitation/create" {
            self.check_startup_live()?;
            if !self.elicitation_enabled {
                incoming.error(self.bounds, -32602, "Elicitation was not advertised")
            } else if let Some(handler) = handler.as_deref_mut() {
                let pauses = self.enter_human_wait()?;
                let budget = self.human_wait_budget(pauses.startup_wait.as_ref());
                let paused = tokio::time::Instant::now();
                let answer = match tokio::time::timeout(
                    budget,
                    self.await_answer(handler, incoming, dispatch, progress),
                )
                .await
                {
                    Ok(answer) => answer,
                    Err(_) => {
                        handler
                            .cancelled()
                            .map_err(ChannelError::CancelAtDeadline)?;
                        Ok(Some(Ok(serde_json::json!({"action":"cancel"}))))
                    }
                };
                let elapsed = paused.elapsed();
                self.record_human_pause(elapsed);
                let answer = answer?;
                self.check_startup_live()?;
                drop(pauses);
                *deadline = deadline
                    .checked_add(elapsed)
                    .ok_or(ChannelError::TimedOut)?;
                let Some(answer) = answer else {
                    return Ok(None);
                };
                self.elicitation_response(incoming, answer)
            } else {
                incoming.error(
                    self.bounds,
                    -32601,
                    "Elicitation is unavailable for this operation",
                )
            }
        } else {
            incoming.error(self.bounds, -32601, "Unsupported server method")
        }
        .map_err(ChannelError::Protocol)?;
        Ok(Some(response))
    }

    fn enter_human_wait(&self) -> Result<HumanWaitPauses, ChannelError> {
        let _transport_pause = self
            .human_wait
            .as_ref()
            .map(|wait| wait.enter())
            .transpose()
            .map_err(DisconnectError::HumanWait)?;
        let startup_wait = self
            .startup_lease
            .as_ref()
            .map(|lease| lease.human_wait().clone());
        let _startup_pause = startup_wait
            .as_ref()
            .map(|wait| wait.enter())
            .transpose()
            .map_err(DisconnectError::HumanWait)?;
        let _server_pause = self
            .startup_lease
            .as_ref()
            .map(|lease| lease.server_human_wait().enter())
            .transpose()
            .map_err(DisconnectError::HumanWait)?;
        Ok(HumanWaitPauses {
            _startup_pause,
            _server_pause,
            _transport_pause,
            startup_wait,
        })
    }

    fn human_wait_budget(&self, startup_wait: Option<&crate::client::HumanWait>) -> Duration {
        self.startup_human_remaining
            .map(|remaining| {
                startup_wait.map_or(remaining, |wait| {
                    remaining
                        .min(Duration::from_secs(10 * 60).saturating_sub(wait.paused_elapsed()))
                })
            })
            .unwrap_or(Duration::from_secs(10 * 60))
    }

    fn record_human_pause(&mut self, elapsed: Duration) {
        self.human_paused = self.human_paused.saturating_add(elapsed);
        if let Some(remaining) = &mut self.startup_human_remaining {
            *remaining = remaining.saturating_sub(elapsed);
        }
    }

    pub(super) async fn settle_url_requirements(
        &mut self,
        requirements: &crate::elicitation::UrlRequirements,
        handler: &mut Option<&mut dyn ServerRequestHandler>,
        dispatch: Option<&grapt_store::form::global::CallDispatch>,
    ) -> ChannelError {
        use crate::elicitation::UrlElicitationOutcome as Outcome;
        if !self.elicitation_enabled || self.negotiated_protocol != Some("2025-11-25") {
            return ChannelError::UrlElicitationRequired(Outcome::NotNegotiated);
        }
        let Some(handler) = handler.as_deref_mut() else {
            return ChannelError::UrlElicitationRequired(Outcome::NoRecipient);
        };
        if let Err(error) = self.check_startup_live() {
            return error;
        }
        let pauses = match self.enter_human_wait() {
            Ok(pauses) => pauses,
            Err(error) => return error,
        };
        let budget = self.human_wait_budget(pauses.startup_wait.as_ref());
        if budget.is_zero() {
            drop(pauses);
            return ChannelError::UrlElicitationRequired(Outcome::Expired);
        }
        let paused = tokio::time::Instant::now();
        let settled =
            tokio::time::timeout(budget, handler.require_urls(requirements, dispatch)).await;
        self.record_human_pause(paused.elapsed());
        drop(pauses);
        if let Err(error) = self.check_startup_live() {
            let _ = handler.cancelled();
            return error;
        }
        match settled {
            Ok(Ok(outcome)) => ChannelError::UrlElicitationRequired(outcome),
            Ok(Err(RequestError::UrlNotNegotiated)) => {
                ChannelError::UrlElicitationRequired(Outcome::NotNegotiated)
            }
            Ok(Err(RequestError::NoRecipient)) => {
                ChannelError::UrlElicitationRequired(Outcome::NoRecipient)
            }
            Ok(Err(_)) => ChannelError::UrlElicitationRequired(Outcome::Failed),
            Err(_) => match handler.cancelled() {
                Ok(()) => ChannelError::UrlElicitationRequired(Outcome::Expired),
                Err(error) => ChannelError::CancelAtDeadline(error),
            },
        }
    }

    fn elicitation_response(
        &self,
        incoming: &crate::incoming::ServerRequest,
        answer: Result<Value, RequestError>,
    ) -> Result<Vec<u8>, McpProtocolError> {
        match answer {
            Ok(result) => incoming.result(self.bounds, result),
            Err(
                RequestError::Url(_)
                | RequestError::UrlNotNegotiated
                | RequestError::FormNotNegotiated
                | RequestError::FormSchema(
                    FormSchemaError::UnsupportedMode
                    | FormSchemaError::MissingSchema
                    | FormSchemaError::SchemaType
                    | FormSchemaError::UnsupportedSchemaKeyword { .. }
                    | FormSchemaError::MissingProperties
                    | FormSchemaError::FieldBound
                    | FormSchemaError::RequiredFields
                    | FormSchemaError::UnknownRequiredField
                    | FormSchemaError::RepeatedRequiredField
                    | FormSchemaError::FieldIdentity
                    | FormSchemaError::UnsupportedFieldType
                    | FormSchemaError::FieldValue { .. }
                    | FormSchemaError::UnsupportedFieldKeyword { .. }
                    | FormSchemaError::ArrayItems
                    | FormSchemaError::UnsupportedArrayItems
                    | FormSchemaError::SelectionType
                    | FormSchemaError::EnumType
                    | FormSchemaError::LabelsWithoutEnum
                    | FormSchemaError::EnumBound
                    | FormSchemaError::EnumLabels
                    | FormSchemaError::EnumValue
                    | FormSchemaError::EnumLabel
                    | FormSchemaError::SelectionBound
                    | FormSchemaError::SelectionOptionSets
                    | FormSchemaError::SelectionOption
                    | FormSchemaError::UnsupportedSelectionOption
                    | FormSchemaError::SelectionValue
                    | FormSchemaError::SelectionLabel,
                )
                | RequestError::MessageBound
                | RequestError::RecipientRegistry
                | RequestError::NoRecipient
                | RequestError::FormId(_)
                | RequestError::ElicitationId
                | RequestError::EventId(_)
                | RequestError::ConfirmDecision
                | RequestError::Election(_)
                | RequestError::Form(_)
                | RequestError::SessionForm(_)
                | RequestError::Gateway(_)
                | RequestError::WriterTask(_)
                | RequestError::FormMissing
                | RequestError::BindingChanged
                | RequestError::OwnerLost
                | RequestError::Settlement { .. },
            ) => incoming.error(
                self.bounds,
                -32602,
                "The elicitation request could not be accepted",
            ),
        }
    }

    async fn await_answer(
        &mut self,
        handler: &mut dyn ServerRequestHandler,
        request: &crate::incoming::ServerRequest,
        dispatch: Option<&grapt_store::form::global::CallDispatch>,
        progress: Option<&dyn ProgressObserver>,
    ) -> Result<Option<Result<Value, RequestError>>, ChannelError> {
        let mut waiting = handler.answer(request, dispatch);
        let mut notifications = 0;
        while notifications < 32 {
            let frame = tokio::select! {
                answer = &mut waiting => return Ok(Some(answer)),
                frame = self.read_frame() => frame?,
            };
            let notification = match crate::incoming::classify_frame(self.bounds, &frame)
                .map_err(ChannelError::Protocol)?
            {
                crate::incoming::IncomingFrame::Notification(notification) => notification,
                crate::incoming::IncomingFrame::ServerRequest(request)
                    if matches!(request.method(), "roots/list" | "ping") =>
                {
                    self.admit_startup_request()?;
                    let response = if request.method() == "ping" {
                        request.result(self.bounds, serde_json::json!({}))
                    } else {
                        self.roots_response(&request)
                    }
                    .map_err(ChannelError::Protocol)?;
                    tokio::time::timeout(Duration::from_secs(5), self.write_frame(&response))
                        .await
                        .map_err(|_| ChannelError::TimedOut)??;
                    notifications += 1;
                    continue;
                }
                crate::incoming::IncomingFrame::ServerRequest(_)
                | crate::incoming::IncomingFrame::Reply(_) => {
                    return Err(ChannelError::Protocol(McpProtocolError::Malformed(
                        "server sent a request or reply before settling its elicitation".into(),
                    )));
                }
            };
            self.admit_startup_request()?;
            if notification["method"] == "notifications/progress" {
                if let Some(progress) = progress {
                    progress.notify(&notification["params"]);
                }
                tokio::task::yield_now().await;
                continue;
            }
            notifications += 1;
            if let Some(signal) = &self.catalog_signal {
                signal.accept(&notification);
            }
            if notification["method"] == "notifications/cancelled"
                && notification["params"]["requestId"] == *request.id()
            {
                drop(waiting);
                handler
                    .cancelled()
                    .map_err(ChannelError::CancelNotification)?;
                return Ok(None);
            }
        }
        Err(ChannelError::Protocol(McpProtocolError::Malformed(
            "server notification bound while awaiting elicitation".into(),
        )))
    }
}
