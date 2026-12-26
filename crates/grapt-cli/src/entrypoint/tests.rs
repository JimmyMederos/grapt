use std::cell::Cell;
use std::rc::Rc;

use super::release;

#[test]
fn an_embedders_finish_hook_is_constructed_only_inside_tokio() -> std::io::Result<()> {
    use crate::host::{CliHost, Finished, Host, HostFuture};
    struct Embedder(std::sync::atomic::AtomicBool);
    impl CliHost for Embedder {
        fn finish(&self) -> Option<HostFuture<'_, Finished>> {
            self.0.store(
                tokio::runtime::Handle::try_current().is_ok(),
                std::sync::atomic::Ordering::Release,
            );
            None
        }
    }
    let embedder = std::sync::Arc::new(Embedder(false.into()));
    let host = Host::embedded(embedder.clone());
    let finish = host.finish(2);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        assert_eq!(finish.resolve().await, (2, false));
        assert!(embedder.0.load(std::sync::atomic::Ordering::Acquire));
        assert!(matches!(
            super::terminal(&["--invalid".into()], &host),
            crate::execution::Execution::Async(_)
        ));
    });
    Ok(())
}

/// Records whether it was dropped, as a held lock would be released.
struct Witness(Rc<Cell<bool>>);

impl Drop for Witness {
    fn drop(&mut self) {
        self.0.set(true);
    }
}

#[test]
fn a_detached_service_keeps_the_guard_until_exit_and_a_clean_finish_releases_it() {
    let released = Rc::new(Cell::new(false));
    release(Witness(Rc::clone(&released)), true);
    assert!(!released.get(), "a detached service released the guard");
    release(Witness(Rc::clone(&released)), false);
    assert!(released.get(), "a clean finish kept the guard");
}
