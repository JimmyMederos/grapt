//! Service process boundaries: an idle main thread parks, and a store from
//! before the mailbox scan indexes gains them after readiness.
use super::*;
#[path = "native_boundary/deferred_indexes.rs"]
mod deferred_indexes;
#[path = "native_boundary/idle_cpu.rs"]
mod idle_cpu;

type TestResult = Result<(), Box<dyn std::error::Error>>;

pub(super) fn stop_cleanly(mut child: process_fixture::ManagedChild, root: &Path) -> TestResult {
    drop(child.stdin.take());
    let wait = PollDeadline::within(Duration::from_secs(10));
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        assert!(wait.pending(), "service did not stop after control EOF");
        thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success(), "service stop was not graceful: {status}");
    assert!(
        !root.join("registration").exists(),
        "graceful stop retained service registration"
    );
    Ok(())
}
