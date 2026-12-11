//! Kill points for the crash tests of the crates built on the sender. A test child process sets
//! `JAVELIN_SENDER_KILL_AT` to `name` or `name#n` and is killed with SIGKILL the first (or
//! n-th) time it reaches that point, so a test stops a real process between two steps of a
//! Publish or a rebase without timing. Only this crate's own test build has them, and builds
//! with the `kill-points` feature.

#[cfg(all(unix, any(test, feature = "kill-points")))]
pub(crate) fn point(name: &str) {
    use std::sync::{Mutex, OnceLock};

    static TARGET: OnceLock<Option<(String, u64)>> = OnceLock::new();
    static HITS: Mutex<u64> = Mutex::new(0);
    let target = TARGET.get_or_init(|| {
        let value = std::env::var("JAVELIN_SENDER_KILL_AT").ok()?;
        Some(match value.split_once('#') {
            Some((name, count)) => (name.to_owned(), count.parse().unwrap_or(1)),
            None => (value, 1),
        })
    });
    let Some((target, count)) = target else {
        return;
    };
    if target != name {
        return;
    }
    let mut hits = HITS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    *hits += 1;
    if *hits == *count {
        // SAFETY: kill(2) on this process's own ID with a constant signal number.
        unsafe {
            libc::kill(libc::getpid(), libc::SIGKILL);
        }
        // The signal may land a moment after kill returns; no further step may run.
        loop {
            std::thread::park();
        }
    }
}

#[cfg(not(all(unix, any(test, feature = "kill-points"))))]
#[inline(always)]
pub(crate) fn point(_name: &str) {}
