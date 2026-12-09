//! Preserve causes across the tool session owner’s existing text boundary.

use crate::dogfood::process_control::ShellControl;
use std::future::Future;

// The terminal registry still renders its failures. Retain a completed
// exchange's typed error alongside that rendering without changing ownership,
// cancellation, or the ordering of cleanup and result delivery.
pub(super) async fn run_owned<T, E, F, Fut>(
    terminals: &super::TerminalRegistry,
    session: grapt_types::SessionId,
    work: F,
) -> Result<T, OwnedError<E>>
where
    T: Send + 'static,
    E: std::error::Error + Send + 'static,
    F: FnOnce(ShellControl) -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, E>> + Send + 'static,
{
    let (source, mut cause) = tokio::sync::oneshot::channel();
    terminals
        .run_helper_owned(session, move |control| async move {
            work(control).await.map_err(|error| {
                let message = error.to_string();
                let _ = source.send(error);
                message
            })
        })
        .await
        .map_err(|message| OwnedError {
            message,
            source: cause.try_recv().ok(),
        })
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub(super) struct OwnedError<E: std::error::Error + 'static> {
    message: String,
    #[source]
    source: Option<E>,
}
