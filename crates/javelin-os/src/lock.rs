use std::{
    fs::{File, OpenOptions, TryLockError},
    io,
    path::Path,
    time::{Duration, Instant},
};

/// An advisory lock on a lock file, held until dropped. The operating system releases it when
/// the holding process exits for any reason, including `kill -9`, so a lock never outlives its
/// owner and nothing has to clean up after a crash.
///
/// The lock file is created if missing and never deleted: deleting a lock file while another
/// process waits on it would let two holders in.
#[derive(Debug)]
pub struct FileLock {
    file: File,
}

impl FileLock {
    fn open(path: &Path) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
    }

    /// Waits, without using CPU, until the exclusive lock is free.
    pub fn acquire(path: &Path) -> io::Result<Self> {
        let file = Self::open(path)?;
        file.lock()?;
        Ok(Self { file })
    }

    /// Takes the exclusive lock if it is free right now. `Ok(None)` means another holder has it.
    pub fn try_acquire(path: &Path) -> io::Result<Option<Self>> {
        let file = Self::open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { file })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    /// Tries for the exclusive lock at once, then about every millisecond until `wait` has
    /// passed. No try starts after the deadline, so a lock freed later is never taken. For
    /// short waits only (a hook's 5 ms try for the save lock).
    pub fn acquire_within(path: &Path, wait: Duration) -> io::Result<Option<Self>> {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(lock) = Self::try_acquire(path)? {
                return Ok(Some(lock));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            std::thread::sleep(left.min(Duration::from_millis(1)));
            if Instant::now() >= deadline {
                return Ok(None);
            }
        }
    }

    /// Waits for a shared lock: many readers, no exclusive holder.
    pub fn acquire_shared(path: &Path) -> io::Result<Self> {
        let file = Self::open(path)?;
        file.lock_shared()?;
        Ok(Self { file })
    }

    /// True while some process holds the exclusive lock. The answer can be stale the moment
    /// it returns; use it only as a hint ("is a sender alive?").
    pub fn is_held(path: &Path) -> io::Result<bool> {
        Ok(Self::try_acquire(path)?.is_none())
    }

    /// The open lock file, for a holder that also keeps a few bytes in it.
    pub fn file(&self) -> &File {
        &self.file
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_exclusive_holder_at_a_time_and_release_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("save.lock");
        let held = FileLock::acquire(&path).unwrap();
        assert!(FileLock::try_acquire(&path).unwrap().is_none());
        assert!(FileLock::is_held(&path).unwrap());
        let started = Instant::now();
        assert!(
            FileLock::acquire_within(&path, Duration::from_millis(5))
                .unwrap()
                .is_none()
        );
        assert!(started.elapsed() >= Duration::from_millis(5));
        drop(held);
        assert!(!FileLock::is_held(&path).unwrap());
        assert!(
            FileLock::acquire_within(&path, Duration::from_millis(5))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn shared_holders_coexist_and_exclude_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("budget.lock");
        let first = FileLock::acquire_shared(&path).unwrap();
        let second = FileLock::acquire_shared(&path).unwrap();
        assert!(FileLock::try_acquire(&path).unwrap().is_none());
        drop((first, second));
        assert!(FileLock::try_acquire(&path).unwrap().is_some());
    }

    #[test]
    fn a_waiter_gets_the_lock_when_the_holder_lets_go() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sender.lock");
        let held = FileLock::acquire(&path).unwrap();
        let waiter = std::thread::spawn({
            let path = path.clone();
            move || FileLock::acquire(&path).map(|_| ())
        });
        std::thread::sleep(Duration::from_millis(20));
        assert!(!waiter.is_finished());
        drop(held);
        waiter.join().unwrap().unwrap();
    }
}
