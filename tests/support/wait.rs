//! Waiting for a condition, shared by `tests/support` and the crate's own unit tests (`src/lib.rs`
//! includes this file under `cfg(test)`).
//!
//! A test that sleeps a fixed time and then asserts fails on a loaded machine and wastes time on
//! an idle one. Wait for the condition instead: a passing test goes on as soon as it holds, and
//! the limit, [`PATIENCE`], only bounds how long a failing one takes. When a test checks that
//! something ends promptly *instead of* waiting for a slow server or timeout, its limit must stay
//! below that alternative ending; such tests name their own limit next to the alternative.
#![allow(dead_code)]

use std::future::Future;
use std::time::{Duration, Instant};

/// How long a test waits for something that should happen soon. Generous on purpose: the
/// machines that run the suite are often loaded far beyond their cores.
pub const PATIENCE: Duration = Duration::from_secs(60);

/// How often a condition is checked again.
const POLL: Duration = Duration::from_millis(10);

/// Check `poll` until it returns a value, and return that value. Panics, naming `what`, once
/// [`PATIENCE`] has passed.
pub fn wait_for<T>(what: &str, mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(value) = poll() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "gave up after {PATIENCE:?} waiting for {what}"
        );
        std::thread::sleep(POLL);
    }
}

/// Check `condition` until it holds. Panics, naming `what`, once [`PATIENCE`] has passed.
pub fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    wait_for(what, || condition().then_some(()));
}

/// [`wait_for`] for async tests: it sleeps on the runtime between checks, so tasks on the same
/// runtime (such as a mock server) keep running.
pub async fn wait_for_async<T, F>(what: &str, mut poll: impl FnMut() -> F) -> T
where
    F: Future<Output = Option<T>>,
{
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(value) = poll().await {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "gave up after {PATIENCE:?} waiting for {what}"
        );
        tokio::time::sleep(POLL).await;
    }
}

/// Wait until `child` exits and return its status. Panics, naming `what`, once [`PATIENCE`] has
/// passed; the child is killed first, so a failing test leaves nothing running.
pub fn wait_for_exit(what: &str, child: &mut std::process::Child) -> std::process::ExitStatus {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("gave up after {PATIENCE:?} waiting for {what}");
        }
        std::thread::sleep(POLL);
    }
}
