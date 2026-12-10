use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

use super::Watcher;

#[test]
fn watcher_unwinding_completion_and_panic_propagation() -> Result<(), Box<dyn std::error::Error>> {
    let stopped = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&stopped);
    let unwound = std::panic::catch_unwind(move || {
        let _w = Watcher::spawn("test watcher", move |done| {
            let _ = done.recv();
            std::thread::sleep(Duration::from_millis(200));
            seen.store(true, Ordering::Release);
        });
        std::panic::panic_any("interface panicked");
    });
    assert!(unwound.is_err(), "the owner did not panic");
    assert!(
        stopped.load(Ordering::Acquire),
        "owner returned before watcher finished"
    );
    let watcher = Watcher::spawn("test watcher", |done| done.recv().is_err())?;
    assert_eq!(watcher.finish().ok(), Some(true));
    let panic = std::panic::catch_unwind(|| {
        let _w = Watcher::<()>::spawn("w", |_| std::panic::panic_any("watcher panicked"));
    });
    let Err(payload) = panic else {
        panic!("the watcher's panic was dropped with it")
    };
    assert_eq!(super::panic_text(payload.as_ref()), "watcher panicked");
    Ok(())
}
