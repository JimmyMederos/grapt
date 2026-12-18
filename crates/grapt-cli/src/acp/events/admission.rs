//! Admitting one prompt under the client's own input id, and settling a
//! cancel that reached it before its turn began.
//!
//! The id is chosen before the request leaves, so whatever becomes of the
//! answer, a stop can name the input the service may have admitted: the
//! service admits a prompt under exactly the id it carries, and an exact
//! repeat of that request reconciles with the admission it already made.
use super::*;
use crate::acp::client_slot::unanswered;
use crate::acp::turns::StopOutcome;
use std::future::Future;

/// Sends of one prompt whose answers were lost, before the loss is reported.
const ADMISSION_ATTEMPTS: u32 = 4;
/// How long a cancelled turn waits for its stop to settle before it reports
/// the cancel as unconfirmed.
pub(super) const STOP_SETTLE_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// The last answer to a prompt's sends, and whether an earlier send's
/// answer was lost before it.
pub(super) struct Sent<T> {
    answer: Result<T, ApiClientError>,
    earlier_lost: bool,
}

impl<T> Sent<T> {
    /// Whether the answers prove the service admitted nothing: a definite
    /// refusal, with no earlier send that may have committed unheard. A
    /// refusal of a repeat (a conflict, say) says nothing of that earlier
    /// send, so the input stays uncertain until a stop settles it.
    fn nothing_admitted(&self) -> bool {
        matches!(&self.answer, Err(error) if !unanswered(error)) && !self.earlier_lost
    }
}

/// Send one prompt until an answer says what became of it.
///
/// A lost answer is followed by the same request after a backoff while the
/// turn is uncancelled. A cancel ends the backoff at once and sends nothing
/// more, so the stop waiting on this submission runs now rather than after
/// a fresh send it would have to chase.
pub(super) async fn send_until_answered<T, F, Fut>(turn: &Turn, mut send: F) -> Sent<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, ApiClientError>>,
{
    let mut delay = std::time::Duration::from_millis(50);
    let mut earlier_lost = false;
    let mut attempt = 1;
    loop {
        let answer = send().await;
        let retry = attempt < ADMISSION_ATTEMPTS
            && matches!(&answer, Err(error) if unanswered(error))
            && !turn.is_cancelled();
        if retry {
            tokio::select! {
                biased;
                () = turn.cancel_signal() => {}
                () = tokio::time::sleep(delay) => {}
            }
        }
        if !retry || turn.is_cancelled() {
            return Sent {
                answer,
                earlier_lost,
            };
        }
        earlier_lost = true;
        delay = delay.saturating_mul(2);
        attempt += 1;
    }
}

impl AcpService {
    /// Submit `body` as `turn`'s prompt and return the service's answer.
    ///
    /// `None` only when nothing of the prompt can run: the turn was cancelled
    /// before it submitted, the service refused its only answered send, or
    /// the cancel's stop was answered (the input is withdrawn, barred before
    /// admission, or its run stopped). A cancel whose stop went unanswered is
    /// reported as an error: the input may still run, so it is never called
    /// cancelled.
    ///
    /// An uncancelled prompt whose answer was lost is sent again, unchanged:
    /// the service reconciles the repeat with the admission it may already
    /// have made, so the turn follows that input's real outcome and never
    /// stops work another prompt may share. A refusal of such a repeat says
    /// nothing of the earlier send, which may have been admitted.
    pub(super) async fn admit_prompt(
        &self,
        state: &AttachedSession,
        turn: &mut Turn,
        mut body: Value,
    ) -> Result<Option<Value>, RpcFault> {
        let minted = self.mint_input()?;
        body["id"] = json!(minted);
        let request = route::json(
            route::to(
                Operation::Session(SessionOperation::Prompt),
                Some(&state.id),
            )
            .map_err(remote)?,
            &body,
        )
        .map_err(remote)?;
        let answered = |sent: &Sent<Value>| {
            let admitted = sent.answer.as_ref().ok()?.pointer("/data/id")?;
            admitted.as_str().map(str::to_owned)
        };
        let resend = &*turn;
        let submitted = send_until_answered(resend, || self.client().send_wire::<Value>(&request));
        let Some(sent) = turn.submit_input(minted, submitted, answered).await else {
            return Ok(None);
        };
        let nothing_admitted = sent.nothing_admitted();
        match sent.answer {
            Ok(admitted) => Ok(Some(admitted)),
            Err(error) if !turn.is_cancelled() => Err(remote(error)),
            // The only answered send was refused: nothing of it can run.
            Err(_) if nothing_admitted => Ok(None),
            // The service may have admitted it, or may yet: only the
            // cancel's answered stop (which bars the id even before its
            // admission arrives) makes the cancel true.
            Err(error) => match turn.stop_settled(STOP_SETTLE_WAIT).await {
                StopOutcome::Confirmed => Ok(None),
                StopOutcome::Unconfirmed => Err(RpcFault::internal(format!(
                    "the prompt was cancelled while its admission was uncertain ({error}), \
                     and the stop was not confirmed: it may still run"
                ))),
            },
        }
    }

    /// What a stop that settled before `input`'s turn began achieved, read
    /// from durable truth rather than assumed from the stop's answer.
    ///
    /// Still queued, the input may run: the cancel is not confirmed, and the
    /// turn reports that instead of a cancel. Neither queued nor in history,
    /// the admitted input was withdrawn and never runs: cancelled. In
    /// history, it was promoted: `None`, and the caller follows its run to
    /// the terminal that run really reached.
    pub(super) async fn cancel_before_start(
        &self,
        state: &AttachedSession,
        input: &str,
        outcome: crate::acp::turns::StopOutcome,
    ) -> Result<Option<Value>, RpcFault> {
        if self.still_queued(state, input).await? {
            let why = match outcome {
                crate::acp::turns::StopOutcome::Confirmed => "the service kept it queued",
                crate::acp::turns::StopOutcome::Unconfirmed => "the stop was not answered",
            };
            return Err(RpcFault::internal(format!(
                "the prompt was cancelled but is still queued ({why}): it may still run"
            )));
        }
        match self.promotion_state(state, input).await? {
            PromotionState::Queued => Ok(Some(cancelled())),
            PromotionState::Active(_) | PromotionState::Superseded(_) => Ok(None),
        }
    }

    /// Whether `input` is still admitted and awaiting promotion. Read before
    /// history: an input absent here was withdrawn or promoted already, and
    /// a promotion is then in history.
    async fn still_queued(&self, state: &AttachedSession, input: &str) -> Result<bool, RpcFault> {
        let request = route::to(
            Operation::Session(SessionOperation::PendingList),
            Some(&state.id),
        )
        .map_err(remote)?;
        let response = self.client().get_value(&request).await.map_err(remote)?;
        let rows = response
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| RpcFault::internal("pending input response is malformed"))?;
        Ok(rows
            .iter()
            .any(|row| row.get("id").and_then(Value::as_str) == Some(input)))
    }
}

#[cfg(test)]
mod tests {
    use super::{send_until_answered, ApiClientError};
    use crate::acp::turns::PromptGate;
    use std::future::{poll_fn, Future};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::task::Poll;

    fn lost() -> ApiClientError {
        ApiClientError::TransportStalled {
            failures: 1,
            service: "fixture".to_owned(),
            last: "the answer was lost".to_owned(),
        }
    }

    #[tokio::test]
    async fn a_cancel_during_the_backoff_sends_nothing_more() {
        let gate = Arc::new(PromptGate::default());
        let Some(turn) = Arc::clone(&gate).register().begin().await else {
            panic!("an idle Session refused its first turn");
        };
        let sends = AtomicUsize::new(0);
        let sending = send_until_answered(&turn, || {
            sends.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Err::<(), _>(lost()))
        });
        tokio::pin!(sending);
        assert!(
            poll_fn(|cx| Poll::Ready(sending.as_mut().poll(cx).is_pending())).await,
            "the first send's answer was lost, so it waits out a backoff"
        );
        assert_eq!(sends.load(Ordering::SeqCst), 1);
        gate.cancel_registered();
        // No time passes: the cancel alone must end the backoff, so the stop
        // waiting on this submission runs now, not after the backoff.
        let sent = match poll_fn(|cx| Poll::Ready(sending.as_mut().poll(cx))).await {
            Poll::Ready(sent) => sent,
            Poll::Pending => panic!("a cancel did not end the backoff at once"),
        };
        assert_eq!(
            sends.load(Ordering::SeqCst),
            1,
            "a cancel during the backoff must not send the prompt again"
        );
        assert!(
            !sent.nothing_admitted(),
            "a lost answer never proves nothing was admitted"
        );
    }

    #[tokio::test]
    async fn a_refused_repeat_after_a_lost_answer_proves_nothing() {
        let gate = Arc::new(PromptGate::default());
        let Some(turn) = Arc::clone(&gate).register().begin().await else {
            panic!("an idle Session refused its first turn");
        };
        let sends = AtomicUsize::new(0);
        let sent = send_until_answered(&turn, || {
            let answer: Result<(), _> = match sends.fetch_add(1, Ordering::SeqCst) {
                0 => Err(lost()),
                _ => Err(ApiClientError::Status(http::StatusCode::CONFLICT)),
            };
            std::future::ready(answer)
        })
        .await;
        assert_eq!(sends.load(Ordering::SeqCst), 2);
        assert!(
            !sent.nothing_admitted(),
            "the first send may have committed before its answer was lost"
        );

        let refused = send_until_answered(&turn, || {
            std::future::ready(Err::<(), _>(ApiClientError::Status(
                http::StatusCode::CONFLICT,
            )))
        })
        .await;
        assert!(
            refused.nothing_admitted(),
            "a refusal of the only send admitted nothing"
        );
    }
}
