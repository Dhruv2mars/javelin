//! Kill points for the crash tests. A test child process sets `JAVELIN_MACHINE_KILL_AT` to
//! `name` or `name#n` and is killed with SIGKILL the first (or n-th) time it reaches that
//! point, so a test can stop a real process between any two steps without timing. Only this
//! crate's own test build has them.

#[cfg(all(test, unix))]
pub(crate) fn point(name: &str) {
    use std::sync::{Mutex, OnceLock};

    static TARGET: OnceLock<Option<(String, u64)>> = OnceLock::new();
    static HITS: Mutex<u64> = Mutex::new(0);
    let target = TARGET.get_or_init(|| {
        let value = std::env::var("JAVELIN_MACHINE_KILL_AT").ok()?;
        Some(match value.split_once('#') {
            Some((name, count)) => (name.to_owned(), count.parse().unwrap_or(1)),
            None => (value, 1),
        })
    });
    if let Some((target, count)) = target
        && target == name
    {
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
}

#[cfg(not(all(test, unix)))]
#[inline(always)]
pub(crate) fn point(_name: &str) {}
