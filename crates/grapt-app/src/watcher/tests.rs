use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::Watcher;

#[test]
fn an_owner_unwinding_from_a_panic_still_waits_for_its_watcher() {
    let stopped = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&stopped);
    let unwound = std::panic::catch_unwind(move || {
        let _watcher = Watcher::spawn("test watcher", move |done| {
            // Released only by the owner's drop, then slow to stop.
            let _released = done.recv();
            std::thread::sleep(Duration::from_millis(200));
            seen.store(true, Ordering::Release);
        });
        std::panic::panic_any("interface panicked");
    });
    assert!(unwound.is_err(), "the owner did not panic");
    assert!(
        stopped.load(Ordering::Acquire),
        "the owner returned before its watcher finished"
    );
}

#[test]
fn a_finished_watcher_returns_its_result() -> Result<(), Box<dyn std::error::Error>> {
    let watcher = Watcher::spawn("test watcher", |done| done.recv().is_err())?;
    assert_eq!(watcher.finish().ok(), Some(true));
    Ok(())
}
