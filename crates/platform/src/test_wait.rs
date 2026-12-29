//! Waits for the tests that follow a thread. The thread and the test each hold a share of one
//! [`Arc`] that nothing else holds, so the test holds it alone once the thread has ended.

use std::sync::Arc;
use std::sync::atomic::{Ordering, fence};

/// How many hold `shared`, the test included. What a thread wrote before it dropped its share is
/// seen once the count no longer includes it.
pub(crate) fn holders<T: ?Sized>(shared: &Arc<T>) -> usize {
    let holders = Arc::strong_count(shared);
    // Pairs with the release when a share is dropped.
    fence(Ordering::Acquire);
    holders
}

/// Wait until `done`. The thread that holds `shared` ending `without` it fails the test.
#[track_caller]
pub(crate) fn until<T: ?Sized>(shared: &Arc<T>, without: &str, mut done: impl FnMut() -> bool) {
    loop {
        // Read first, so what the thread did before it ended counts.
        let ended = holders(shared) == 1;
        if done() {
            return;
        }
        assert!(!ended, "the thread ended without {without}");
        std::thread::yield_now();
    }
}

/// Wait until the thread that holds `shared` has ended.
pub(crate) fn until_ended<T: ?Sized>(shared: &Arc<T>) {
    while holders(shared) > 1 {
        std::thread::yield_now();
    }
}
