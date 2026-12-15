//! Which Sessions the coordinator reported as interrupted, recorded under the
//! lock terminal publication takes.

use std::sync::Mutex;

use grapt_types::SessionId;

#[derive(Debug, Default)]
pub struct InterruptTruth {
    sessions: Mutex<Vec<SessionId>>,
}

impl InterruptTruth {
    /// Observe the coordinator decision while holding the same lock terminal
    /// publication takes. The ordering matters: cancellation may release the
    /// drain immediately after `interrupt` returns, so recording after this
    /// critical section would let success publication race ahead of the exact
    /// `Interrupted` outcome.
    pub fn observe<E, F>(
        &self,
        session: &SessionId,
        interrupt: F,
    ) -> Result<grapt_runtime::InterruptOutcome, E>
    where
        F: FnOnce() -> Result<grapt_runtime::InterruptOutcome, E>,
    {
        let mut sessions = match self.sessions.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let outcome = interrupt()?;
        if matches!(outcome, grapt_runtime::InterruptOutcome::Interrupted)
            && !sessions.contains(session)
        {
            sessions.push(session.clone());
        }
        Ok(outcome)
    }

    pub fn take(&self, session: &SessionId) -> bool {
        let mut sessions = match self.sessions.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        sessions
            .iter()
            .position(|held| held == session)
            .map(|position| sessions.remove(position))
            .is_some()
    }

    #[cfg(test)]
    fn take_after_observed_attempt(
        &self,
        session: &SessionId,
        attempted: &std::sync::Barrier,
    ) -> (bool, bool) {
        match self.sessions.try_lock() {
            Ok(mut sessions) => {
                let _ = attempted.wait();
                let took = sessions
                    .iter()
                    .position(|held| held == session)
                    .map(|position| sessions.remove(position))
                    .is_some();
                (false, took)
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                let _ = attempted.wait();
                (true, self.take(session))
            }
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                let mut sessions = poisoned.into_inner();
                let _ = attempted.wait();
                let took = sessions
                    .iter()
                    .position(|held| held == session)
                    .map(|position| sessions.remove(position))
                    .is_some();
                (false, took)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};
    use std::thread;

    use grapt_runtime::InterruptOutcome;
    use grapt_types::SessionId;

    use super::InterruptTruth;

    fn session(value: &str) -> SessionId {
        match value.parse() {
            Ok(session) => session,
            Err(_) => panic!("test SessionId is valid"),
        }
    }

    #[test]
    fn coordinator_noop_and_error_never_leak_interrupted_terminal_truth() {
        let truth = InterruptTruth::default();
        let session = session("ses_interrupt_noop");

        let no_op = truth.observe::<&str, _>(&session, || Ok(InterruptOutcome::NoOpIdle));
        assert_eq!(no_op.ok(), Some(InterruptOutcome::NoOpIdle));
        assert!(
            !truth.take(&session),
            "post-run/pre-active-map NoOpIdle leaked an interrupted terminal"
        );

        let failed = truth.observe(&session, || Err("coordinator refused"));
        assert!(failed.is_err(), "coordinator refusal became success");
        assert!(
            !truth.take(&session),
            "coordinator error leaked an interrupted terminal into a later run"
        );
    }

    #[test]
    fn interrupted_outcome_is_recorded_before_terminal_publication_can_read_it() {
        let truth = Arc::new(InterruptTruth::default());
        let session = session("ses_interrupt_order");
        let entered = Arc::new(Barrier::new(2));
        let terminal_attempted = Arc::new(Barrier::new(2));

        let observer_truth = Arc::clone(&truth);
        let observer_session = session.clone();
        let observer_entered = Arc::clone(&entered);
        let observer_terminal_attempted = Arc::clone(&terminal_attempted);
        let observer = thread::spawn(move || {
            observer_truth.observe::<&str, _>(&observer_session, || {
                let _ = observer_entered.wait();
                let _ = observer_terminal_attempted.wait();
                Ok(InterruptOutcome::Interrupted)
            })
        });

        let _ = entered.wait();
        let terminal_truth = Arc::clone(&truth);
        let terminal_session = session.clone();
        let terminal = thread::spawn(move || {
            terminal_truth.take_after_observed_attempt(&terminal_session, &terminal_attempted)
        });

        match observer.join() {
            Ok(Ok(InterruptOutcome::Interrupted)) => {}
            Ok(other) => panic!("coordinator outcome changed: {other:?}"),
            Err(_) => panic!("interrupt observer panicked"),
        }
        match terminal.join() {
            Ok((true, true)) => {}
            Ok((false, _)) => {
                panic!("terminal reader never blocked under interrupted outcome custody")
            }
            Ok((true, false)) => {
                panic!("terminal publication outran interrupted outcome custody")
            }
            Err(_) => panic!("terminal reader panicked"),
        }
    }
}
