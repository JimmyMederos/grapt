//! Carry each Session's token calibration and learned body limits through its
//! durable log, so a restarted process estimates from them instead of the
//! byte bound, and trims toward the body its target last accepted.
use super::*;

impl LiveLocation {
    /// Seed the Session's calibration from its log before its first plan, and
    /// the execution's `diagnosis` with it: a requested compaction runs before
    /// that plan records one.
    pub(super) fn restore_calibration(
        &self,
        session: &SessionId,
        target: &ResolvedModelTarget,
        diagnosis: &crate::continuation::admission::DiagnosisSlot,
    ) {
        self.continuation.calibrations.restore(
            session,
            target,
            || {
                let session = session.clone();
                self.access.read_blocking(move |inbox| {
                    grapt_session::notice::latest_token_calibration(
                        inbox.store().connection(),
                        &session,
                    )
                })
            },
            |reason| {
                crate::diagnostics::report(format!(
                    "session {session}: token calibration is unreadable; estimating without it: {reason}"
                ));
            },
        );
        diagnosis.record_calibration(
            self.continuation
                .calibrations
                .calibration_for(session, target),
        );
    }

    /// Seed the Session's body limits from its log before its first plan.
    pub(super) fn restore_body_limits(&self, session: &SessionId) {
        let restored = self
            .continuation
            .compaction_recovery
            .restore_body_limits(session, || {
                let session = session.clone();
                self.access.read_blocking(move |inbox| {
                    grapt_session::notice::latest_body_limits(inbox.store().connection(), &session)
                })
            });
        if let Err(reason) = restored {
            crate::diagnostics::report(format!(
                "session {session}: body limits are unreadable; trimming without them: {reason}"
            ));
        }
    }

    /// Record the Session's body limits once its execution settled, where
    /// they changed. A failed write costs only the next process's first trim.
    pub(super) fn persist_body_limits(&self, session: &SessionId) {
        let written =
            self.continuation
                .compaction_recovery
                .persist_body_limits(session, |limits| {
                    let (session, limits) = (session.clone(), limits.to_vec());
                    self.access.write_blocking(move |store, authorities| {
                        grapt_session::notice::record_body_limits(
                            store,
                            authorities,
                            &session,
                            &limits,
                        )
                        .map(drop)
                    })
                });
        if let Err(reason) = written {
            crate::diagnostics::report(format!(
                "session {session}: body limits were not recorded: {reason}"
            ));
        }
    }

    /// Record the Session's calibration once its execution's requests settled,
    /// its final measured call folded in first. A failed write costs only the
    /// next process's first estimate.
    pub(super) fn persist_calibration(&self, session: &SessionId) {
        self.continuation.calibrations.fold_last(session, |attempt| {
            let (owner, attempt) = (session.clone(), attempt.clone());
            let usage = self.access.read_blocking(move |inbox| {
                crate::continuation::confirmed_usage_in(inbox, &owner, &attempt)
            });
            match usage {
                Ok(usage) => usage.input,
                Err(reason) => {
                    crate::diagnostics::report(format!(
                        "session {session}: final call usage is unreadable; calibration keeps its earlier sample: {reason}"
                    ));
                    None
                }
            }
        });
        let written = self
            .continuation
            .calibrations
            .persist(session, |calibration| {
                let (session, calibration) = (session.clone(), calibration.clone());
                self.access.write_blocking(move |store, authorities| {
                    grapt_session::notice::record_token_calibration(
                        store,
                        authorities,
                        &session,
                        &calibration,
                    )
                    .map(drop)
                })
            });
        if let Err(reason) = written {
            crate::diagnostics::report(format!(
                "session {session}: token calibration was not recorded: {reason}"
            ));
        }
    }
}
