//! Blocking work an async caller awaits without holding a runtime worker.
//!
//! An embedded host's start, stop and drop block, and the interface owns its
//! thread for its whole run, so each runs on a thread of its own. A caller
//! that stops waiting leaves the work to finish there: what it returns is
//! dropped on that thread, never on a runtime worker.
use grapt_cli::{ExitClass, HostFailure};

pub(crate) async fn run<T, W>(name: &str, work: W) -> Result<T, HostFailure>
where
    T: Send + 'static,
    W: FnOnce() -> T + Send + 'static,
{
    let (result, answer) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            // A caller that stopped waiting gets nothing; the result is
            // dropped here instead.
            if let Err(unclaimed) = result.send(work()) {
                drop(unclaimed);
            }
        })
        .map_err(|error| HostFailure {
            class: ExitClass::Child,
            message: format!(
                "{name} thread could not start: {:?}; free system resources and retry",
                error.kind()
            ),
        })?;
    answer.await.map_err(|_| HostFailure {
        class: ExitClass::Child,
        message: format!("{name} thread panicked; see the server log"),
    })
}
