//! One prompt turn at a time per attached Session, and cancels scoped to it.
//!
//! Two concurrent `session/prompt` calls for one Session would each project
//! the same Session events to the client. Turns are therefore serialized. A
//! `session/cancel` ends the running turn and every turn already waiting
//! behind it, but never a turn the client sends after the cancel.
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use grapt_types::SessionId;
use tokio::sync::{watch, Mutex, MutexGuard, OwnedMutexGuard};

#[derive(Debug)]
pub(super) struct PromptGate {
    turn: Arc<Mutex<()>>,
    /// Lets an already-submitting prompt settle before its interrupt is sent.
    admission: Mutex<()>,
    /// Reserved by the reader until the interrupt settles. Further cancels
    /// share that interrupt while no later turn can start.
    interrupt: Arc<Mutex<()>>,
    generation: watch::Sender<u64>,
}

impl Default for PromptGate {
    fn default() -> Self {
        Self {
            turn: Arc::new(Mutex::new(())),
            admission: Mutex::new(()),
            interrupt: Arc::new(Mutex::new(())),
            generation: watch::Sender::new(0),
        }
    }
}

/// A prompt registered in frame order, before its task can begin the turn.
#[derive(Debug)]
pub(super) struct PromptIntent {
    gate: Arc<PromptGate>,
    cancel: watch::Receiver<u64>,
    /// The cancel generation at registration. Any later generation cancels
    /// this intent for good, however many times its waits have observed it.
    registered: u64,
}

impl PromptIntent {
    /// Wait for the Session's previous turn, checking for any cancel since registration.
    pub(super) async fn begin(mut self) -> Option<Turn> {
        let registered = self.registered;
        let held = tokio::select! {
            biased;
            _ = self.cancel.wait_for(|generation| *generation != registered) => return None,
            held = async {
                let held = Arc::clone(&self.gate.turn).lock_owned().await;
                drop(self.gate.interrupt.lock().await);
                held
            } => held,
        };
        (!self.is_cancelled()).then_some(Turn {
            _held: held,
            intent: self,
        })
    }

    fn is_cancelled(&self) -> bool {
        *self.cancel.borrow() != self.registered
    }
}

/// A running turn. `cancelled` resolves when the client cancels it.
#[derive(Debug)]
pub(super) struct Turn {
    _held: OwnedMutexGuard<()>,
    intent: PromptIntent,
}

impl Turn {
    /// Resolves once the client cancels this turn, and immediately on every
    /// later call: a turn cancelled once stays cancelled.
    pub(super) async fn cancelled(&mut self) {
        let registered = self.intent.registered;
        if self
            .intent
            .cancel
            .wait_for(|generation| *generation != registered)
            .await
            .is_err()
        {
            std::future::pending::<()>().await;
        }
    }

    /// A cancel during stream setup invalidates this turn before it can submit.
    /// Once submission begins, any interrupt waits for the admission outcome.
    pub(super) async fn submit<T>(&self, request: impl Future<Output = T>) -> Option<T> {
        let _admission = self.intent.gate.admission.lock().await;
        if self.intent.is_cancelled() {
            return None;
        }
        Some(request.await)
    }
}

impl PromptGate {
    pub(super) fn register(self: Arc<Self>) -> PromptIntent {
        let cancel = self.generation.subscribe();
        let registered = *cancel.borrow();
        PromptIntent {
            cancel,
            registered,
            gate: self,
        }
    }

    /// Cancel the running turn and every intent registered so far.
    pub(super) fn cancel_registered(&self) {
        self.generation
            .send_modify(|value| *value = value.wrapping_add(1));
    }

    /// Mark every earlier intent at dispatch and reserve any interrupt before
    /// returning its I/O to the caller.
    pub(super) fn cancel<T>(
        self: Arc<Self>,
        request: impl Future<Output = T>,
    ) -> Option<impl Future<Output = T>> {
        self.cancel_registered();
        let interrupt = Arc::clone(&self.interrupt).try_lock_owned().ok()?;
        let running = self.turn.try_lock().is_err();
        running.then_some(async move {
            let _interrupt = interrupt;
            self.interrupt_after_submit(request).await
        })
    }

    pub(super) async fn reserve_interrupt(&self) -> MutexGuard<'_, ()> {
        self.interrupt.lock().await
    }

    pub(super) async fn reserve_admission(&self) -> MutexGuard<'_, ()> {
        self.admission.lock().await
    }

    pub(super) async fn interrupt_after_submit<T>(&self, request: impl Future<Output = T>) -> T {
        let _admission = self.reserve_admission().await;
        request.await
    }
}

#[derive(Debug, Default)]
pub(super) struct PromptGates(Mutex<BTreeMap<SessionId, Arc<PromptGate>>>);

impl PromptGates {
    pub(super) async fn get(&self, session: &SessionId) -> Arc<PromptGate> {
        Arc::clone(self.0.lock().await.entry(session.clone()).or_default())
    }

    /// Forget a detached Session's gate, cancelling what it still holds: a
    /// queued prompt never starts on a Session this client no longer serves,
    /// and a running turn's permission waits end now.
    pub(super) async fn remove(&self, session: &SessionId) {
        if let Some(gate) = self.0.lock().await.remove(session) {
            gate.cancel_registered();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PromptGate, PromptGates};
    use std::future::{poll_fn, Future};
    use std::sync::Arc;
    use std::task::Poll;
    use std::time::Duration;

    #[tokio::test]
    async fn a_cancel_wakes_waiting_turns_and_blocks_later_ones_until_the_interrupt_finishes() {
        let gate = Arc::new(PromptGate::default());
        assert!(Arc::clone(&gate).cancel(async {}).is_none());
        let Some(mut first) = Arc::clone(&gate).register().begin().await else {
            panic!("an idle Session refused its first turn");
        };
        let waiting = Arc::clone(&gate).register().begin();
        tokio::pin!(waiting);
        assert!(poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx).is_pending())).await);
        let Some(interrupt) = Arc::clone(&gate).cancel(async { "interrupt" }) else {
            panic!("a running turn must be interrupted");
        };
        tokio::time::timeout(Duration::from_secs(1), first.cancelled())
            .await
            .unwrap_or_else(|_| panic!("the running turn missed its cancel"));
        assert!(
            tokio::time::timeout(Duration::from_secs(1), waiting)
                .await
                .is_ok_and(|turn| turn.is_none()),
            "a cancelled intent must resolve while the running turn still holds the lock"
        );
        drop(first);
        let later = gate.register().begin();
        tokio::pin!(later);
        assert!(poll_fn(|cx| Poll::Ready(later.as_mut().poll(cx).is_pending())).await);
        assert_eq!(interrupt.await, "interrupt");
        assert!(
            later.await.is_some(),
            "a later turn must run after the interrupt"
        );
    }

    #[tokio::test]
    async fn a_cancelled_turn_stays_cancelled_for_every_later_wait() {
        let gate = Arc::new(PromptGate::default());
        let Some(mut turn) = Arc::clone(&gate).register().begin().await else {
            panic!("an idle Session refused its first turn");
        };
        drop(Arc::clone(&gate).cancel(async {}));
        for wait in ["first", "second", "third"] {
            assert!(
                tokio::time::timeout(Duration::from_secs(1), turn.cancelled())
                    .await
                    .is_ok(),
                "the {wait} permission wait missed a cancel the turn already saw"
            );
        }
        assert!(
            turn.submit(async {}).await.is_none(),
            "a cancelled turn submitted after observing its cancel"
        );
    }

    #[tokio::test]
    async fn detaching_a_session_cancels_its_running_turn_and_every_queued_prompt() {
        let gates = PromptGates::default();
        let Ok(session) = "ses_detach".parse::<grapt_types::SessionId>() else {
            panic!("the fixture Session id is invalid");
        };
        let Some(mut running) = gates.get(&session).await.register().begin().await else {
            panic!("an idle Session refused its first turn");
        };
        let queued = gates.get(&session).await.register().begin();
        tokio::pin!(queued);
        assert!(poll_fn(|cx| Poll::Ready(queued.as_mut().poll(cx).is_pending())).await);
        gates.remove(&session).await;
        assert!(
            tokio::time::timeout(Duration::from_secs(1), running.cancelled())
                .await
                .is_ok(),
            "a running turn's permission wait outlived its Session's detach"
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(1), queued)
                .await
                .is_ok_and(|turn| turn.is_none()),
            "a queued prompt must not start on a detached Session"
        );
    }
}
