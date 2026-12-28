//! Staged request dispatch, response-head timeout handling, and HTTP refusal
//! interpretation for [`StagedAttempt`].

use std::time::Duration;

use crate::classify::{classify_error, failure, parse_retry_after_at};
use crate::credential::CredentialLease;
use crate::fragment::{AttemptFragment, ProviderFailureClass};
use crate::transport::client_pool::{ConnectionLeaseGuard, ScopedClients};
use crate::transport::dispatch::DispatchTiming;
use crate::transport::renewal::{self, AttemptRenewal};
use crate::transport::slot::AttemptSlot;
use crate::transport::stream::{ProviderStream, RouteDecoder};

use super::chronology::OrdinaryForm;
use super::{ProviderOpen, StagedAttempt, StagedTurn, TURN_STATE_HEADER};

/// Preserve the failure class for ordinary retry and billing policy, but
/// distinguish local preparation from a failure after dispatch.
fn unsent(class: ProviderFailureClass, message: String) -> AttemptFragment {
    let mut fragment = failure(class, message);
    if let AttemptFragment::ProviderFailure { classification, .. } = &mut fragment {
        *classification = Some(crate::FailureClassification::LocalPreparation);
    }
    fragment
}

impl StagedAttempt {
    pub(crate) fn wire_bytes(&self) -> u64 {
        self.wire_bytes
    }

    pub(crate) fn cache_fingerprint(
        &self,
    ) -> Option<grapt_types::request_cache::RequestCacheFingerprint> {
        self.request_fingerprint.as_ref()?.durable()
    }

    pub(crate) fn conversation_share(&self) -> Option<(u64, u64)> {
        let request = self.request_fingerprint.as_ref()?;
        let stable = request
            .tools_bytes
            .checked_add(request.instructions_bytes)?;
        let conversation = request.body_bytes.saturating_sub(stable);
        Some((
            u64::try_from(conversation).ok()?,
            u64::try_from(request.body_bytes).ok()?,
        ))
    }

    pub(crate) fn diagnostic_session(&mut self, session: &grapt_types::SessionId) {
        // Diagnostic attribution cannot reject an otherwise valid attempt.
        self.diagnostic_session = (session.as_str().len() <= 128).then(|| session.clone());
    }

    /// Send the staged request. The single point at which bytes leave the
    /// process for this attempt.
    pub(crate) async fn send(
        self,
        activity: Option<&crate::ProviderActivityObserver>,
        http_refusal: &mut Option<u16>,
        body_size_refusal: &mut bool,
        credential_refusal: &mut bool,
    ) -> ProviderOpen {
        let StagedAttempt {
            clients,
            client_generation,
            wire_bytes: _,
            request_fingerprint,
            diagnostic_session,
            diagnostic_model,
            request,
            error_text,
            error_lease,
            credential_owner,
            dispatch,
            response_head,
            decoder,
            slot,
            capture,
            turn,
            ordinary,
        } = self;

        let prepared =
            match renewal::prepare(credential_owner, request, error_lease, response_head).await {
                Ok(prepared) => prepared,
                Err(error) => {
                    clients.invalidate_generation(client_generation);
                    *credential_refusal = true;
                    return ProviderOpen::Failed(Box::new(unsent(
                        error.failure_class(),
                        error.to_string(),
                    )));
                }
            };
        let renewal::Prepared {
            request,
            lease: error_lease,
            renewal,
        } = prepared;

        // Reservations may predate a different request's 429. Recheck at the
        // dispatch boundary, including callers that stage without reserving.
        if let Err(error) = slot.wait_for_cooldown(activity).await {
            return ProviderOpen::Failed(Box::new(unsent(
                ProviderFailureClass::Transport,
                error.to_string(),
            )));
        }

        // Witness seam: the last point before any request byte leaves. It is
        // gated on the explicit testkit feature and is a no-op in every other
        // build, so the race between a Step cancel and the outbound send can be
        // forced deterministically instead of caught by luck.
        #[cfg(any(test, feature = "loopback-testkit"))]
        if let Err(reason) = crate::transport::send_seam::hold(
            dispatch.as_ref().map(|(_, attempt)| attempt),
            diagnostic_session.as_ref(),
            response_head,
        )
        .await
        {
            // An enabled hold that cannot establish its ordering refuses the
            // attempt instead of sending untested.
            return ProviderOpen::Failed(Box::new(unsent(
                ProviderFailureClass::Transport,
                reason.to_string(),
            )));
        }

        // The response-head deadline. `send` resolves when the response
        // headers arrive, so this bounds exactly the head phase and nothing of
        // the body stream, which the `StepPolicy` silence windows own.
        let mut timing = dispatch.map(|(observer, attempt)| observer.dispatched(attempt));
        if let Some(timing) = &mut timing {
            timing.request(diagnostic_session, request_fingerprint, diagnostic_model);
        }
        DispatchState {
            clients,
            client_generation,
            error_text,
            error_lease,
            renewal,
            timing,
            response_head,
            decoder,
            slot,
            capture,
            turn,
            ordinary,
        }
        .execute(request, http_refusal, body_size_refusal)
        .await
    }
}

struct DispatchState {
    clients: ScopedClients,
    client_generation: u64,
    error_text: Option<crate::ProviderErrorText>,
    error_lease: Option<CredentialLease>,
    renewal: Option<AttemptRenewal>,
    timing: Option<DispatchTiming>,
    response_head: Duration,
    decoder: RouteDecoder,
    slot: AttemptSlot,
    capture: Option<crate::transport::capture::CaptureTap>,
    turn: Option<StagedTurn>,
    ordinary: Option<OrdinaryForm>,
}

impl DispatchState {
    async fn execute(
        mut self,
        request: reqwest::RequestBuilder,
        http_refusal: &mut Option<u16>,
        body_size_refusal: &mut bool,
    ) -> ProviderOpen {
        let mut retry_without_turn_state = self
            .turn
            .as_ref()
            .filter(|turn| turn.sent.is_some())
            .and_then(|_| request.try_clone());
        let mut retry_ordinary = self.ordinary.take().zip(request.try_clone());
        let mut offered = None;
        let (mut response, mut connection_guard) = match self.send_request(request).await {
            Ok(sent) => sent,
            Err(fragment) => return ProviderOpen::Failed(fragment),
        };

        loop {
            let status = response.status();
            self.record_response_head(&response, status.as_u16()).await;
            if !status.is_success() {
                let retry = RetryForms {
                    without_turn_state: status.as_u16() == 400
                        && retry_without_turn_state.is_some()
                        && self.turn.as_ref().is_some_and(|turn| turn.sent.is_some()),
                    ordinary: status.as_u16() == 400 && retry_ordinary.is_some(),
                };
                match self
                    .interpret_refusal(response, &mut connection_guard, retry)
                    .await
                {
                    RefusalOutcome::RetryWithoutTurnState => {
                        if let Some(turn) = self.turn.as_mut() {
                            turn.sent = None;
                        }
                        match self
                            .send_without_turn_state(retry_without_turn_state.take())
                            .await
                        {
                            Ok((next, next_guard)) => {
                                response = next;
                                connection_guard = next_guard;
                                continue;
                            }
                            Err(fragment) => return ProviderOpen::Failed(fragment),
                        }
                    }
                    RefusalOutcome::RetryOrdinaryForm => {
                        match self.send_ordinary(retry_ordinary.take()).await {
                            Ok((next, next_guard, form)) => {
                                response = next;
                                connection_guard = next_guard;
                                offered = Some(form);
                                continue;
                            }
                            Err(fragment) => return ProviderOpen::Failed(fragment),
                        }
                    }
                    RefusalOutcome::Refused {
                        open,
                        body_too_large,
                    } => {
                        *http_refusal = Some(status.as_u16());
                        *body_size_refusal = body_too_large;
                        return open;
                    }
                }
            }

            if let Some(renewal) = self.renewal {
                renewal.accepted().await;
            }
            if let Some(form) = offered {
                form.accepted();
                self.decoder = self.decoder.with_ordinary_instructions();
            }

            return ProviderOpen::Streaming(Box::new(
                ProviderStream::new(
                    response,
                    self.decoder,
                    self.slot,
                    self.capture,
                    self.timing,
                    connection_guard,
                )
                .redacting(self.error_lease),
            ));
        }
    }

    async fn interpret_refusal(
        &mut self,
        response: reqwest::Response,
        connection_guard: &mut ConnectionLeaseGuard,
        retry: RetryForms,
    ) -> RefusalOutcome {
        ResponseRefusal {
            route: overflow_route(&self.decoder),
            response_head: self.response_head,
            lease: self.error_lease.as_ref(),
            slot: &self.slot,
            timing: self.timing.as_ref(),
            renewal: self.renewal.as_ref(),
            turn: self.turn.as_ref(),
            error_text: &mut self.error_text,
        }
        .interpret(response, connection_guard, retry)
        .await
    }

    async fn send_request(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<(reqwest::Response, ConnectionLeaseGuard), Box<AttemptFragment>> {
        let guard = self.clients.guard(self.client_generation);
        map_send_outcome(
            tokio::time::timeout(self.response_head, request.send()).await,
            self.clients.uses_https_proxy(),
            guard,
        )
    }

    async fn send_without_turn_state(
        &self,
        held: Option<reqwest::RequestBuilder>,
    ) -> Result<(reqwest::Response, ConnectionLeaseGuard), Box<AttemptFragment>> {
        let Some((client, Ok(mut built))) = held.map(reqwest::RequestBuilder::build_split) else {
            return Err(Box::new(failure(
                ProviderFailureClass::Transport,
                "could not rebuild request without rejected turn-state header",
            )));
        };
        built.headers_mut().remove(TURN_STATE_HEADER);
        let guard = self.clients.guard(self.client_generation);
        map_send_outcome(
            tokio::time::timeout(self.response_head, client.execute(built)).await,
            self.clients.uses_https_proxy(),
            guard,
        )
    }

    /// Send the held-back ordinary form in place of a refused chronological one.
    async fn send_ordinary(
        &self,
        held: Option<(OrdinaryForm, reqwest::RequestBuilder)>,
    ) -> Result<(reqwest::Response, ConnectionLeaseGuard, OrdinaryForm), Box<AttemptFragment>> {
        let Some((mut form, (client, Ok(mut built)))) =
            held.map(|(form, request)| (form, request.build_split()))
        else {
            return Err(Box::new(failure(
                ProviderFailureClass::Transport,
                "could not rebuild the refused request in its ordinary form",
            )));
        };
        form.rewrite(&mut built);
        let guard = self.clients.guard(self.client_generation);
        let sent = tokio::time::timeout(self.response_head, client.execute(built)).await;
        map_send_outcome(sent, self.clients.uses_https_proxy(), guard)
            .map(|(response, guard)| (response, guard, form))
    }

    async fn record_response_head(&mut self, response: &reqwest::Response, status: u16) {
        // Record the response head even if the error body stalls or the
        // caller cancels before a retry can be considered.
        if matches!(status, 401 | 403) {
            if let Some(renewal) = &self.renewal {
                renewal.rejected();
            }
            self.clients.invalidate_generation(self.client_generation);
        }
        if let Some(timing) = self.timing.as_mut() {
            timing.response_head(status);
        }
        if let Some((turn, token)) = self.turn.as_ref().zip(
            response
                .headers()
                .get(TURN_STATE_HEADER)
                .and_then(|value| value.to_str().ok()),
        ) {
            turn.handle.capture(&turn.account, &turn.model, token).await;
        }
    }
}

fn map_send_outcome(
    sent: Result<Result<reqwest::Response, reqwest::Error>, tokio::time::error::Elapsed>,
    proxied: bool,
    guard: ConnectionLeaseGuard,
) -> Result<(reqwest::Response, ConnectionLeaseGuard), Box<AttemptFragment>> {
    match sent {
        Err(_elapsed) => Err(Box::new(failure(
            ProviderFailureClass::Transport,
            if proxied {
                "the response-head deadline elapsed before the provider replied through the configured HTTPS proxy"
            } else {
                "the response-head deadline elapsed before the provider replied"
            },
        ))),
        Ok(Err(_error)) => {
            // The reqwest error is deliberately not rendered into the
            // message: it can contain the request URL, proxy credentials, and,
            // on some paths, header context.
            Err(Box::new(failure(
                ProviderFailureClass::Transport,
                if proxied {
                    "the provider connection failed through the configured HTTPS proxy before a response was received"
                } else {
                    "the provider connection failed before a response was received"
                },
            )))
        }
        Ok(Ok(response)) => Ok((response, guard)),
    }
}

/// Which altered request this attempt still holds.
struct RetryForms {
    without_turn_state: bool,
    ordinary: bool,
}

enum RefusalOutcome {
    RetryWithoutTurnState,
    RetryOrdinaryForm,
    Refused {
        open: ProviderOpen,
        body_too_large: bool,
    },
}

struct ResponseRefusal<'a> {
    route: crate::classify::OverflowRoute,
    response_head: Duration,
    lease: Option<&'a CredentialLease>,
    slot: &'a AttemptSlot,
    timing: Option<&'a DispatchTiming>,
    renewal: Option<&'a AttemptRenewal>,
    turn: Option<&'a StagedTurn>,
    error_text: &'a mut Option<crate::ProviderErrorText>,
}

impl ResponseRefusal<'_> {
    async fn interpret(
        self,
        mut response: reqwest::Response,
        connection_guard: &mut ConnectionLeaseGuard,
        retry: RetryForms,
    ) -> RefusalOutcome {
        let status = response.status();
        // Read at most 16 KiB under a deadline to recognize the exact
        // overflow condition and the vendor's machine words. A client
        // error's failure message carries only the masked, 512-byte
        // preview of that body; unknown, oversized or unreadable bodies
        // keep the ordinary status classification.
        let retry_after = parse_retry_after_at(
            response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok()),
            response
                .headers()
                .get("date")
                .and_then(|value| value.to_str().ok()),
        );
        let details = match tokio::time::timeout(
            self.response_head.min(Duration::from_secs(5)),
            crate::classify::error_details(
                &mut response,
                self.route,
                // The excerpt is shown for every failed status, so the body
                // is read for a 5xx as well as a 4xx. Classification still
                // parses only a client-error body, so a 5xx gains no typed
                // verdict from its own bytes.
                self.lease,
            ),
        )
        .await
        {
            Ok(details) => {
                // Only disarm when the error body drained cleanly to EOF with
                // no timeout, truncation, or read error.
                if details.body_complete {
                    connection_guard.disarm();
                }
                details
            }
            Err(_elapsed) => Default::default(),
        };
        if details.rejected_turn_state {
            if let Some((turn, sent)) = self
                .turn
                .and_then(|turn| turn.sent.as_deref().map(|sent| (turn, sent)))
            {
                turn.handle.reject(&turn.account, &turn.model, sent).await;
                if retry.without_turn_state {
                    return RefusalOutcome::RetryWithoutTurnState;
                }
            }
        }
        let class = classify_error(status.as_u16(), retry_after, &details);
        if details.body_complete
            && retry.ordinary
            && class == ProviderFailureClass::InvalidRequest
            && details.classification.is_none()
            && !details.body_too_large
        {
            return RefusalOutcome::RetryOrdinaryForm;
        }
        if let crate::ProviderFailureClass::RateLimit { retry_after } = &class {
            self.slot.rate_limited(*retry_after);
        }
        // The volatile diagnostic gets the vendor's machine words as typed
        // fields; the failure message gets only the masked preview.
        if let Some(timing) = self.timing {
            timing.refused(
                status.as_u16(),
                details.error_type.clone(),
                details.error_code.clone(),
            );
        }
        // The failure row states the status, the vendor's machine code and a
        // bounded, already-redacted excerpt of the vendor's own message, so
        // a user sees why the provider refused without opting in. The
        // opt-in only ever added a copy of the FULL body to a file; it no
        // longer gates what the row says.
        let message = crate::transport::error_text::refusal_message(
            status.as_u16(),
            details.error_code,
            details.text.as_ref(),
        );
        let detail = if status.is_client_error() {
            self.error_text
                .take()
                .map(|policy| policy.report(status.as_u16(), details.text))
        } else {
            None
        };
        let classification = match self.renewal {
            Some(renewal) if renewal.recover(status.as_u16()).await => {
                Some(crate::FailureClassification::CredentialRefreshed)
            }
            _ => crate::classify::refusal_classification(
                status.as_u16(),
                &class,
                details.classification,
            ),
        };
        let fragment = Box::new(AttemptFragment::ProviderFailure {
            class,
            classification,
            diagnostic: None,
            message,
            state: crate::fragment::AdapterState::none(),
        });
        let body_too_large = classification == Some(crate::FailureClassification::ContextOverflow)
            && (status.as_u16() == 413 || details.body_too_large);
        RefusalOutcome::Refused {
            open: match detail {
                Some(detail) => ProviderOpen::FailedWithDetail { fragment, detail },
                None => ProviderOpen::Failed(fragment),
            },
            body_too_large,
        }
    }
}

/// The overflow vocabulary this decoder's route speaks.
fn overflow_route(decoder: &RouteDecoder) -> crate::classify::OverflowRoute {
    use crate::classify::OverflowRoute;
    match decoder {
        RouteDecoder::Anthropic(_) => OverflowRoute::Anthropic,
        RouteDecoder::Responses(_) => OverflowRoute::Responses,
        RouteDecoder::Compatible(_) => OverflowRoute::Compatible,
        RouteDecoder::Gemini(_) => OverflowRoute::Gemini,
        RouteDecoder::Bedrock(_) => OverflowRoute::Bedrock,
        RouteDecoder::Cohere(_) => OverflowRoute::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsent_transport_keeps_local_provenance() {
        assert!(matches!(
            unsent(ProviderFailureClass::Transport, "cooldown registry".into()),
            AttemptFragment::ProviderFailure {
                class: ProviderFailureClass::Transport,
                classification: Some(crate::FailureClassification::LocalPreparation),
                ..
            }
        ));
        assert!(matches!(
            failure(ProviderFailureClass::Transport, "connection closed"),
            AttemptFragment::ProviderFailure {
                classification: None,
                ..
            }
        ));
    }
}
