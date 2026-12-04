use std::cell::Cell;
use std::rc::Rc;

use super::release;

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
