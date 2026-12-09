//! Carry each Session's token calibration through its durable log, so a
//! restarted process estimates from it instead of the byte bound.
use super::*;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct ConfirmedUsageError(String);

impl LiveLocation {
    /// Seed the Session's calibration from its log before its first plan, and
    /// the execution's `diagnosis` with it: a requested compaction runs before
    /// that plan records one.
    pub(super) fn restore_calibration(
        &self,
        session: &SessionId,
        target: &ResolvedModelTarget,
        diagnosis: &crate::dogfood::continuation::admission::DiagnosisSlot,
    ) {
        self.calibrations.restore(session, target, || {
            let session = session.clone();
            self.access
                .read_blocking(move |inbox| {
                    grapt_session::notice::latest_token_calibration(
                        inbox.store().connection(),
                        &session,
                    )
                })
                .map_err(|error| error.to_string())
        });
        diagnosis.record_calibration(self.calibrations.calibration_for(session, target));
    }

    /// Record the Session's calibration once its execution's requests settled,
    /// its final measured call folded in first. A failed write costs only the
    /// next process's first estimate.
    pub(super) fn persist_calibration(&self, session: &SessionId) {
        self.calibrations.fold_last(session, |attempt| {
            let (owner, attempt) = (session.clone(), attempt.clone());
            let usage = self.access.read_blocking(move |inbox| {
                crate::dogfood::continuation::admission::confirmed_usage_in(
                    inbox, &owner, &attempt,
                ).map_err(ConfirmedUsageError)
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
        let written = self.calibrations.persist(session, |calibration| {
            let (session, calibration) = (session.clone(), calibration.clone());
            self.access
                .write_blocking(move |store, authorities| {
                    grapt_session::notice::record_token_calibration(
                        store,
                        authorities,
                        &session,
                        &calibration,
                    )
                    .map(drop)
                })
                .map_err(|error| error.to_string())
        });
        if let Err(reason) = written {
            crate::diagnostics::report(format!(
                "session {session}: token calibration was not recorded: {reason}"
            ));
        }
    }
}
