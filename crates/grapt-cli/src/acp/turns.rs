//! One prompt turn at a time per attached Session, and cancels scoped to it.
//!
//! Two concurrent `session/prompt` calls for one Session would each project
//! the same Session events to the client. Turns are therefore serialized. A
//! `session/cancel` ends the running turn and every turn already waiting
//! behind it, but never a turn the client sends after the cancel.
//!
//! A cancel stops only this client's own input. Another client may share the
//! Session, so a turn whose input is still queued behind that client's run
//! withdraws its input instead of stopping the run, and a turn that never
//! submitted has nothing to stop.
//!
//! Between prompts the Session may run a turn the service woke it for. That
//! turn is nobody's prompt, so while this client follows one a cancel stops it
//! too, by the wake's own input: once a prompt joins its run, that input owns
//! nothing and the stop changes nothing.
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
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
    /// The running turn's own admitted input, written under `admission`.
    /// The service decides whether stopping it withdraws it or stops its run.
    admitted: watch::Sender<Option<String>>,
    /// How the latest stop of the running turn's own input settled, so a
    /// turn waiting on its input learns whether the service confirmed it.
    stops: watch::Sender<Option<StopOutcome>>,
    /// The wake whose turn this client is being shown.
    woken: watch::Sender<Option<String>>,
}

/// How a stop of the running turn's own input settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StopOutcome {
    /// The service answered: the input is withdrawn (or barred before it was
    /// admitted), or the run that took it was stopped or had already ended.
    Confirmed,
    /// No answer arrived after every attempt: the input may still run.
    Unconfirmed,
}

impl Default for PromptGate {
    fn default() -> Self {
        Self {
            turn: Arc::new(Mutex::new(())),
            admission: Mutex::new(()),
            interrupt: Arc::new(Mutex::new(())),
            generation: watch::Sender::new(0),
            admitted: watch::Sender::new(None),
            stops: watch::Sender::new(None),
            woken: watch::Sender::new(None),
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
        if self.is_cancelled() {
            return None;
        }
        // Every earlier stop has settled: only this turn's stops and its own
        // input count now.
        self.gate.admitted.send_replace(None);
        self.gate.stops.send_replace(None);
        let mut stops = self.gate.stops.subscribe();
        stops.mark_unchanged();
        Some(Turn {
            _held: held,
            stops,
            submitted: Arc::new(AtomicBool::new(false)),
            intent: self,
        })
    }

    fn is_cancelled(&self) -> bool {
        *self.cancel.borrow() != self.registered
    }

    /// Resolves once a cancel after this registration arrives.
    pub(super) fn cancel_signal(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut cancel = self.cancel.clone();
        let registered = self.registered;
        async move {
            if cancel
                .wait_for(|generation| *generation != registered)
                .await
                .is_err()
            {
                std::future::pending::<()>().await;
            }
        }
    }
}

/// A running turn. `cancelled` resolves when the client cancels it.
#[derive(Debug)]
pub(super) struct Turn {
    _held: OwnedMutexGuard<()>,
    stops: watch::Receiver<Option<StopOutcome>>,
    /// Whether this turn's prompt left for the service: from then on the
    /// service may hold its input, and only an answered stop withdraws it.
    submitted: Arc<AtomicBool>,
    intent: PromptIntent,
}

/// What a turn ended by its Session's detach may report, read after the turn
/// itself is gone.
///
/// A detach is no proof of a cancel: another window can keep the turn's
/// queued input runnable, and the service's last-window rule then stops
/// nothing. The turn is cancelled only if its prompt never left, or a stop
/// of its input was answered.
#[derive(Debug)]
pub(super) struct Settlement {
    gate: Arc<PromptGate>,
    submitted: Arc<AtomicBool>,
}

impl Settlement {
    /// Whether nothing of the turn's prompt can still run.
    pub(super) fn withdrawn(&self) -> bool {
        !self.submitted.load(Ordering::SeqCst)
            || *self.gate.stops.borrow() == Some(StopOutcome::Confirmed)
    }
}

impl Drop for Turn {
    /// A stop that arrives once an uncancelled turn is over must not name its
    /// input: the run it started may have ended, and the next is not ours. A
    /// cancelled turn keeps it for the stop already dispatched, which may
    /// still be waiting for this turn's admission to settle.
    fn drop(&mut self) {
        if !self.intent.is_cancelled() {
            self.intent.gate.admitted.send_replace(None);
        }
    }
}

impl Turn {
    /// Resolves once the client cancels this turn, and immediately on every
    /// later call: a turn cancelled once stays cancelled.
    pub(super) async fn cancelled(&mut self) {
        self.cancel_signal().await;
    }

    /// Whether the client has cancelled this turn.
    pub(super) fn is_cancelled(&self) -> bool {
        self.intent.is_cancelled()
    }

    /// Whether the service answered a stop of this turn's own input.
    pub(super) fn stop_confirmed(&self) -> bool {
        *self.stops.borrow() == Some(StopOutcome::Confirmed)
    }

    /// [`Self::cancelled`] without borrowing the turn mutably, so a
    /// submission in progress can stop waiting the moment a cancel lands.
    pub(super) fn cancel_signal(&self) -> impl Future<Output = ()> + Send + 'static {
        self.intent.cancel_signal()
    }

    /// What a detach that ends this turn may report about its prompt.
    pub(super) fn settlement(&self) -> Settlement {
        Settlement {
            gate: Arc::clone(&self.intent.gate),
            submitted: Arc::clone(&self.submitted),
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

    /// [`Self::submit`] for a prompt that carries the client's own `input` id.
    /// The id is this turn's before the request leaves, so a stop waiting on
    /// the submission names it even when no answer ever arrives: the service
    /// may have admitted it all the same. An answer naming another id (a
    /// service that ignored the client's) replaces it.
    pub(super) async fn submit_input<T>(
        &self,
        input: String,
        request: impl Future<Output = T>,
        answered: impl FnOnce(&T) -> Option<String>,
    ) -> Option<T> {
        let _admission = self.intent.gate.admission.lock().await;
        if self.intent.is_cancelled() {
            return None;
        }
        self.intent.gate.admitted.send_replace(Some(input));
        self.submitted.store(true, Ordering::SeqCst);
        let admitted = request.await;
        if let Some(input) = answered(&admitted) {
            self.intent.gate.admitted.send_replace(Some(input));
        }
        Some(admitted)
    }

    /// Resolves with each new settlement of a stop of this turn's input, so
    /// a turn still waiting for its promotion learns what the stop achieved
    /// and checks durable truth rather than wait on.
    pub(super) async fn stopped(&mut self) -> StopOutcome {
        loop {
            if self.stops.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
            if let Some(outcome) = *self.stops.borrow_and_update() {
                return outcome;
            }
        }
    }

    /// How the cancel's stop of this turn's input settled: at once if it has,
    /// else once it does. A stop that never settles within `within` counts as
    /// unconfirmed, so nothing is reported cancelled on a guess.
    pub(super) async fn stop_settled(&mut self, within: std::time::Duration) -> StopOutcome {
        match tokio::time::timeout(within, self.stops.wait_for(Option::is_some)).await {
            Ok(Ok(outcome)) => outcome.unwrap_or(StopOutcome::Unconfirmed),
            Ok(Err(_)) | Err(_) => StopOutcome::Unconfirmed,
        }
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

    /// Follow `wake`'s turn, or none: what a cancel stops between prompts.
    pub(super) fn follow(&self, wake: Option<String>) {
        self.woken.send_replace(wake);
    }

    /// The wake whose turn this client is being shown.
    pub(super) fn woken(&self) -> Option<String> {
        self.woken.borrow().clone()
    }

    /// Mark every earlier intent at dispatch and reserve any interrupt before
    /// returning its I/O to the caller. The running turn's own input is
    /// stopped; without one, the woken turn followed when the cancel came.
    pub(super) fn cancel<E, F>(
        self: Arc<Self>,
        stop: impl FnOnce(String) -> F,
    ) -> Option<impl Future<Output = Result<(), E>>>
    where
        F: Future<Output = Result<(), E>>,
    {
        self.cancel_registered();
        let interrupt = Arc::clone(&self.interrupt).try_lock_owned().ok()?;
        let running = self.turn.try_lock().is_err();
        let woken = self.woken();
        (running || woken.is_some()).then_some(async move {
            let _interrupt = interrupt;
            self.stop_own_or(woken, stop).await.map(|_| ())
        })
    }

    pub(super) async fn reserve_interrupt(&self) -> MutexGuard<'_, ()> {
        self.interrupt.lock().await
    }

    pub(super) async fn reserve_admission(&self) -> MutexGuard<'_, ()> {
        self.admission.lock().await
    }

    /// Once any submission settles, stop the turn's own admitted input, once,
    /// and say whether a stop was answered. A turn that admitted nothing has
    /// nothing of its own to stop, and a Session another client is running is
    /// not this client's to stop.
    ///
    /// The running turn learns how the stop settled: answered, or not, in
    /// which case its input may still run and it must not report a cancel.
    pub(super) async fn stop_own_input<E, F>(
        &self,
        stop: impl FnOnce(String) -> F,
    ) -> Result<bool, E>
    where
        F: Future<Output = Result<(), E>>,
    {
        self.stop_own_or(None, stop).await
    }

    /// [`Self::stop_own_input`], or the turn `woken` opened when no turn of
    /// this client's holds an input.
    async fn stop_own_or<E, F>(
        &self,
        woken: Option<String>,
        stop: impl FnOnce(String) -> F,
    ) -> Result<bool, E>
    where
        F: Future<Output = Result<(), E>>,
    {
        let _admission = self.reserve_admission().await;
        let Some(input) = self.admitted.send_replace(None) else {
            let Some(woken) = woken else {
                return Ok(false);
            };
            return stop(woken).await.map(|()| true);
        };
        if let Err(error) = stop(input.clone()).await {
            // Unanswered: a later cancel or close may still stop it.
            self.admitted.send_replace(Some(input));
            self.stops.send_replace(Some(StopOutcome::Unconfirmed));
            return Err(error);
        }
        self.stops.send_replace(Some(StopOutcome::Confirmed));
        Ok(true)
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
    use super::{PromptGate, PromptGates, StopOutcome};
    use std::future::{poll_fn, Future};
    use std::sync::Arc;
    use std::task::Poll;
    use std::time::Duration;

    fn answered(_input: String) -> std::future::Ready<Result<(), ()>> {
        std::future::ready(Ok(()))
    }

    #[tokio::test]
    async fn a_cancel_wakes_waiting_turns_and_blocks_later_ones_until_the_interrupt_finishes() {
        let gate = Arc::new(PromptGate::default());
        assert!(Arc::clone(&gate).cancel(answered).is_none());
        let Some(mut first) = Arc::clone(&gate).register().begin().await else {
            panic!("an idle Session refused its first turn");
        };
        assert!(first
            .submit_input("inp_1".to_owned(), async {}, |()| None)
            .await
            .is_some());
        let waiting = Arc::clone(&gate).register().begin();
        tokio::pin!(waiting);
        assert!(poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx).is_pending())).await);
        let (named, mut stopping) = tokio::sync::mpsc::channel(1);
        let release = Arc::new(tokio::sync::Notify::new());
        let held = Arc::clone(&release);
        let Some(interrupt) = Arc::clone(&gate).cancel(move |input| async move {
            let _sent = named.send(input).await;
            held.notified().await;
            Ok::<(), ()>(())
        }) else {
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
        let interrupt = tokio::spawn(interrupt);
        assert_eq!(
            stopping.recv().await.as_deref(),
            Some("inp_1"),
            "a stop must name the turn's own admitted input"
        );
        drop(first);
        let later = gate.register().begin();
        tokio::pin!(later);
        assert!(poll_fn(|cx| Poll::Ready(later.as_mut().poll(cx).is_pending())).await);
        release.notify_one();
        assert!(matches!(interrupt.await, Ok(Ok(()))));
        assert!(
            later.await.is_some(),
            "a later turn must run after the interrupt"
        );
    }

    #[tokio::test]
    async fn a_turn_that_admitted_nothing_stops_nothing_and_an_answered_stop_wakes_it() {
        let gate = Arc::new(PromptGate::default());
        let Some(mut turn) = Arc::clone(&gate).register().begin().await else {
            panic!("an idle Session refused its first turn");
        };
        let unclaimed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&unclaimed);
        let Some(interrupt) = Arc::clone(&gate).cancel(move |_input| {
            seen.store(true, std::sync::atomic::Ordering::SeqCst);
            std::future::ready(Ok::<(), ()>(()))
        }) else {
            panic!("a running turn must be offered its cancel");
        };
        assert!(interrupt.await.is_ok());
        assert!(
            !unclaimed.load(std::sync::atomic::Ordering::SeqCst),
            "a turn with no admitted input stopped another client's run"
        );
        let stopped = tokio::time::timeout(Duration::from_millis(50), turn.stopped()).await;
        assert!(stopped.is_err(), "no stop was answered for this turn");
        assert_eq!(
            turn.stop_settled(Duration::from_millis(50)).await,
            StopOutcome::Unconfirmed,
            "a turn whose input no stop named has no confirmed stop"
        );

        gate.admitted.send_replace(Some("inp_2".to_owned()));
        let Some(second) = Arc::clone(&gate).cancel(answered) else {
            panic!("a running turn must be offered its cancel");
        };
        assert!(second.await.is_ok());
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), turn.stopped())
                .await
                .ok(),
            Some(StopOutcome::Confirmed),
            "a queued turn missed the answer to its own stop"
        );
        drop(turn);
        assert!(
            gate.admitted.borrow().is_none(),
            "an ended turn left its input for a later stop to name"
        );
    }

    #[tokio::test]
    async fn a_stop_names_the_pre_minted_input_of_an_unanswered_submission_and_wakes_its_turn() {
        let gate = Arc::new(PromptGate::default());
        let Some(mut turn) = Arc::clone(&gate).register().begin().await else {
            panic!("an idle Session refused its first turn");
        };
        let (arrived, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let (sent, held) = (Arc::clone(&arrived), Arc::clone(&release));
        let submitting = async {
            turn.submit_input(
                "msg_minted".to_owned(),
                async move {
                    sent.notify_one();
                    held.notified().await;
                    Err::<(), _>("the answer was lost")
                },
                |_| None,
            )
            .await
        };
        let (named, mut stopping) = tokio::sync::mpsc::channel(2);
        let cancelling = async {
            arrived.notified().await;
            let Some(stop) = Arc::clone(&gate).cancel(move |input| async move {
                let _sent = named.send(input).await;
                // The service committed the withdrawal; its answer is lost.
                Err::<(), _>("unanswered")
            }) else {
                panic!("a running turn must be offered its cancel");
            };
            release.notify_one();
            stop.await
        };
        let (submitted, stopped) = tokio::join!(submitting, cancelling);
        assert!(
            submitted.is_some_and(|answer| answer.is_err()),
            "the submission itself was not cancelled before it left"
        );
        assert!(stopped.is_err(), "an unanswered stop reports its failure");
        assert_eq!(
            stopping.recv().await.as_deref(),
            Some("msg_minted"),
            "a stop during an unanswered submission names the client's own id"
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), turn.stopped())
                .await
                .ok(),
            Some(StopOutcome::Unconfirmed),
            "an unanswered stop must reach its turn as unconfirmed, never as a cancel"
        );
        assert_eq!(
            turn.stop_settled(Duration::from_secs(1)).await,
            StopOutcome::Unconfirmed,
            "a failed stop is never reported as settled"
        );
        assert_eq!(
            gate.admitted.borrow().as_deref(),
            Some("msg_minted"),
            "an unanswered stop keeps the input for a later stop"
        );
    }

    #[tokio::test]
    async fn a_detached_turn_is_withdrawn_only_unsent_or_by_an_answered_stop() {
        let gate = Arc::new(PromptGate::default());
        let Some(turn) = Arc::clone(&gate).register().begin().await else {
            panic!("an idle Session refused its first turn");
        };
        let settlement = turn.settlement();
        assert!(
            settlement.withdrawn(),
            "a prompt that never left can run nowhere"
        );
        assert!(turn
            .submit_input("msg_sent".to_owned(), async {}, |()| None)
            .await
            .is_some());
        gate.cancel_registered();
        let failed = gate
            .stop_own_input(|_input| std::future::ready(Err::<(), ()>(())))
            .await;
        assert!(failed.is_err());
        drop(turn);
        assert!(
            !settlement.withdrawn(),
            "a detach after a failed stop left the input runnable, never cancelled"
        );
        assert!(matches!(gate.stop_own_input(answered).await, Ok(true)));
        assert!(
            settlement.withdrawn(),
            "an answered stop of the input withdraws it"
        );
    }

    #[tokio::test]
    async fn a_cancelled_turn_stays_cancelled_for_every_later_wait() {
        let gate = Arc::new(PromptGate::default());
        let Some(mut turn) = Arc::clone(&gate).register().begin().await else {
            panic!("an idle Session refused its first turn");
        };
        drop(Arc::clone(&gate).cancel(answered));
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
    async fn a_cancel_between_prompts_stops_the_woken_turn_it_found_and_no_later_prompt() {
        let gate = Arc::new(PromptGate::default());
        gate.follow(Some("msg_wake".to_owned()));
        let waiting = Arc::clone(&gate).register().cancel_signal();
        let (named, mut stopping) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let held = Arc::clone(&release);
        let Some(interrupt) = Arc::clone(&gate).cancel(move |input| async move {
            let _sent = named.send(input);
            held.notified().await;
            Ok::<(), ()>(())
        }) else {
            panic!("a woken turn must be interrupted");
        };
        assert!(
            tokio::time::timeout(Duration::from_secs(1), waiting)
                .await
                .is_ok(),
            "the woken turn's permission wait missed the cancel"
        );
        assert!(
            Arc::clone(&gate).cancel(answered).is_none(),
            "a second cancel shares the stop in flight"
        );
        let later = Arc::clone(&gate).register().begin();
        tokio::pin!(later);
        let interrupt = tokio::spawn(interrupt);
        assert_eq!(stopping.recv().await.as_deref(), Some("msg_wake"));
        assert!(poll_fn(|cx| Poll::Ready(later.as_mut().poll(cx).is_pending())).await);
        release.notify_one();
        assert!(matches!(interrupt.await, Ok(Ok(()))));
        let Some(turn) = later.await else {
            panic!("the cancel took a prompt sent after it");
        };
        let sent = turn.submit_input("msg_later".to_owned(), async {}, |()| None);
        assert!(sent.await.is_some() && !turn.is_cancelled());
        assert_eq!(stopping.recv().await, None, "nothing else was stopped");
        gate.follow(None);
        assert!(
            matches!(gate.stop_own_input(answered).await, Ok(true)),
            "the later prompt is still its own to stop"
        );
        drop(turn);
        assert!(
            Arc::clone(&gate).cancel(answered).is_none(),
            "a Session running nothing of this client's has nothing to stop"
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
