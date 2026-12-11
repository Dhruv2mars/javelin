//! Kill and pause points for the crash and interleaving tests. A test child process sets
//! `JAVELIN_MACHINE_KILL_AT` to `name` or `name#n` and is killed with SIGKILL the first (or
//! n-th) time it reaches that point, so a test can stop a real process between any two steps
//! without timing. `JAVELIN_MACHINE_PAUSE_AT` instead stops it there until the test writes a
//! line to its stdin, so a test can act while the child is between two steps. Only this
//! crate's own test build has them, and builds with the `kill-points` feature, which the
//! Layer runtime's tests turn on to stop a hibernation or a scope change between its steps.

#[cfg(all(unix, any(test, feature = "kill-points")))]
pub(crate) fn point(name: &str) {
    use std::sync::{Mutex, OnceLock};

    fn target(var: &str) -> Option<(String, u64)> {
        let value = std::env::var(var).ok()?;
        Some(match value.split_once('#') {
            Some((name, count)) => (name.to_owned(), count.parse().unwrap_or(1)),
            None => (value, 1),
        })
    }
    static KILL: OnceLock<Option<(String, u64)>> = OnceLock::new();
    static PAUSE: OnceLock<Option<(String, u64)>> = OnceLock::new();
    static KILL_HITS: Mutex<u64> = Mutex::new(0);
    static PAUSE_HITS: Mutex<u64> = Mutex::new(0);
    let reached = |target: &Option<(String, u64)>, hits: &Mutex<u64>| {
        let Some((target, count)) = target else {
            return false;
        };
        if target != name {
            return false;
        }
        let mut hits = hits.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *hits += 1;
        *hits == *count
    };
    if reached(
        KILL.get_or_init(|| target("JAVELIN_MACHINE_KILL_AT")),
        &KILL_HITS,
    ) {
        // SAFETY: kill(2) on this process's own ID with a constant signal number.
        unsafe {
            libc::kill(libc::getpid(), libc::SIGKILL);
        }
        // The signal may land a moment after kill returns; no further step may run.
        loop {
            std::thread::park();
        }
    }
    if reached(
        PAUSE.get_or_init(|| target("JAVELIN_MACHINE_PAUSE_AT")),
        &PAUSE_HITS,
    ) {
        use std::io::Write;
        println!("JAVELIN-PAUSED");
        let _ = std::io::stdout().flush();
        let _ = std::io::stdin().read_line(&mut String::new());
    }
}

#[cfg(not(all(unix, any(test, feature = "kill-points"))))]
#[inline(always)]
pub(crate) fn point(_name: &str) {}
