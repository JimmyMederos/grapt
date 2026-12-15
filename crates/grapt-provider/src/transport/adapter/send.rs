//! Staged request dispatch, response-head timeout handling, and HTTP refusal
//! interpretation for [`StagedAttempt`].

use std::time::Duration;

use crate::classify::{classify_error, failure, parse_retry_after_at};
use crate::credential::CredentialLease;
use crate::fragment::{AttemptFragment, ProviderFailureClass};
use crate::transport::dispatch::DispatchTiming;
use crate::transport::renewal::{self, AttemptRenewal};
use crate::transport::slot::AttemptSlot;
use crate::transport::stream::{ProviderStream, RouteDecoder};

use super::{ProviderOpen, StagedAttempt, StagedTurn, TURN_STATE_HEADER};

impl StagedAttempt {
    pub(crate) fn cache_fingerprint(
        &self,
    ) -> Option<grapt_types::request_cache::RequestCacheFingerprint> {
        self.request_fingerprint.as_ref()?.durable()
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
    ) -> ProviderOpen {
        let StagedAttempt {
            clients,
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
        } = self;

        let prepared =
            match renewal::prepare(credential_owner, request, error_lease, response_head).await {
                Ok(prepared) => prepared,
                Err(error) => {
                    clients.invalidate();
                    return ProviderOpen::Failed(Box::new(failure(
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
            return ProviderOpen::Failed(Box::new(failure(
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
            return ProviderOpen::Failed(Box::new(failure(
                ProviderFailureClass::Transport,
                reason.to_string(),
            )));
        }

        // The response-head deadline. `send` resolves when the response
        // headers arrive, so this bounds exactly the head phase and nothing of
        // the body stream, which `StepPolicy::no_progress_timeout` owns.
        let mut timing = dispatch.map(|(observer, attempt)| observer.dispatched(attempt));
        if let Some(timing) = &mut timing {
            timing.request(diagnostic_session, request_fingerprint, diagnostic_model);
        }
        let response = match send_request(request, response_head).await {
            Ok(response) => response,
            Err(fragment) => return ProviderOpen::Failed(fragment),
        };

        let status = response.status();
        if matches!(status.as_u16(), 401 | 403) {
            clients.invalidate();
        }
        if let Some(timing) = timing.as_mut() {
            timing.response_head(status.as_u16());
        }
        if let Some((turn, token)) = turn.as_ref().zip(
            response
                .headers()
                .get(TURN_STATE_HEADER)
                .and_then(|value| value.to_str().ok()),
        ) {
            turn.handle.capture(&turn.account, token).await;
        }
        if !status.is_success() {
            *http_refusal = Some(status.as_u16());
            return ResponseRefusal {
                route: overflow_route(&decoder),
                response_head,
                lease: error_lease.as_ref(),
                slot: &slot,
                timing: timing.as_ref(),
                renewal: renewal.as_ref(),
                turn: turn.as_ref(),
                error_text,
            }
            .interpret(response)
            .await;
        }

        if let Some(renewal) = renewal {
            renewal.accepted().await;
        }

        ProviderOpen::Streaming(Box::new(
            ProviderStream::new(response, decoder, slot, capture, timing).redacting(error_lease),
        ))
    }
}

async fn send_request(
    request: reqwest::RequestBuilder,
    response_head: Duration,
) -> Result<reqwest::Response, Box<AttemptFragment>> {
    let sent = tokio::time::timeout(response_head, request.send()).await;

    match sent {
        Err(_elapsed) => Err(Box::new(failure(
            ProviderFailureClass::Transport,
            "the response-head deadline elapsed before the provider replied",
        ))),
        Ok(Err(_error)) => {
            // The reqwest error is deliberately not rendered into the
            // message: it can contain the request URL and, on some paths,
            // header context.
            Err(Box::new(failure(
                ProviderFailureClass::Transport,
                "the provider connection failed before a response was received",
            )))
        }
        Ok(Ok(response)) => Ok(response),
    }
}

struct ResponseRefusal<'a> {
    route: crate::classify::OverflowRoute,
    response_head: Duration,
    lease: Option<&'a CredentialLease>,
    slot: &'a AttemptSlot,
    timing: Option<&'a DispatchTiming>,
    renewal: Option<&'a AttemptRenewal>,
    turn: Option<&'a StagedTurn>,
    error_text: Option<crate::ProviderErrorText>,
}

impl ResponseRefusal<'_> {
    async fn interpret(self, mut response: reqwest::Response) -> ProviderOpen {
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
        let details = tokio::time::timeout(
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
        .unwrap_or_default();
        if details.rejected_turn_state {
            if let Some((turn, sent)) = self
                .turn
                .and_then(|turn| turn.sent.as_deref().map(|sent| (turn, sent)))
            {
                turn.handle.reject(&turn.account, sent).await;
            }
        }
        let class = classify_error(status.as_u16(), retry_after, &details);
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
                .map(|policy| policy.report(status.as_u16(), details.text))
        } else {
            None
        };
        let classification = match self.renewal {
            Some(renewal) if renewal.recover(status.as_u16()).await => {
                Some(crate::FailureClassification::CredentialRefreshed)
            }
            _ => details.classification,
        };
        let fragment = Box::new(AttemptFragment::ProviderFailure {
            class,
            classification,
            diagnostic: None,
            message,
            state: crate::fragment::AdapterState::none(),
        });
        match detail {
            Some(detail) => ProviderOpen::FailedWithDetail { fragment, detail },
            None => ProviderOpen::Failed(fragment),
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
