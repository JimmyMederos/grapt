//! Product projection of an advisory provider diagnosis for one committed Step.
use super::*;

pub(super) fn record(sink: &LiveSink, failure: &grapt_runtime::owner::StepFailure) {
    let Some(diagnostic) = failure.diagnostic() else {
        return;
    };
    let (session, execution, step, diagnostic) = (
        sink.session.clone(),
        sink.execution.clone(),
        sink.step,
        diagnostic,
    );
    let result = sink.access.write_blocking(move |store, authorities| {
        grapt_session::notice::record_step_failure(
            store,
            authorities,
            &session,
            &execution,
            step,
            diagnostic,
        )
        .map(drop)
        .map_err(|error| error.to_string())
    });
    if let Err(error) = result {
        crate::diagnostics::report(format!(
            "session {} step {}: failure explanation unavailable: {error}",
            sink.session,
            sink.step.value()
        ));
    }
}
