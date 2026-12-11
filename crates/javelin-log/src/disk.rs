//! The file I/O the log does, behind a small trait, so tests can run the log on a simulated
//! disk that loses unflushed bytes (power loss) or stops mid-write (kill). The real
//! implementation is a thin layer over std and `javelin_os`.

use std::{
    any::Any,
    fs::{self, File, OpenOptions},
    io,
    path::Path,
    sync::Arc,
};

/// An open file. Reads and writes are positional, so one handle serves any number of callers
/// and never depends on a cursor.
pub(crate) trait DiskFile: Send + Sync {
    fn len(&self) -> io::Result<u64>;
    /// Fills `buf` from `offset`; a file too short for it is `UnexpectedEof`.
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()>;
    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()>;
    fn set_len(&self, len: u64) -> io::Result<()>;
    /// After this returns, the file's bytes survive power loss.
    fn full_flush(&self) -> io::Result<()>;
}

/// A held lock; dropping it releases the lock.
pub(crate) type Guard = Box<dyn Any + Send>;

pub(crate) trait Disk: Send + Sync {
    fn create_dir_all(&self, dir: &Path) -> io::Result<()>;
    /// The names of the entries in `dir`.
    fn list(&self, dir: &Path) -> io::Result<Vec<String>>;
    fn open(&self, path: &Path, write: bool) -> io::Result<Arc<dyn DiskFile>>;
    fn create_new(&self, path: &Path) -> io::Result<Arc<dyn DiskFile>>;
    fn open_or_create(&self, path: &Path) -> io::Result<Arc<dyn DiskFile>>;
    /// Replaces `to` atomically: a reader opening `to` sees the old file or the new one.
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove(&self, path: &Path) -> io::Result<()>;
    /// Makes creates, renames and removes inside `dir` survive power loss.
    fn flush_dir(&self, dir: &Path) -> io::Result<()>;
    /// The exclusive lock on `path` if it is free now.
    fn try_lock(&self, path: &Path) -> io::Result<Option<Guard>>;
    /// The exclusive lock on `path`, waiting for it.
    fn lock(&self, path: &Path) -> io::Result<Guard>;
}

/// The machine's real filesystem.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RealDisk;

impl RealDisk {
    pub(crate) fn shared() -> Arc<dyn Disk> {
        Arc::new(Self)
    }
}

struct RealFile(File);

impl DiskFile for RealFile {
    fn len(&self) -> io::Result<u64> {
        Ok(self.0.metadata()?.len())
    }

    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::read_exact_at(&self.0, buf, offset)
        }
        #[cfg(windows)]
        {
            let (mut done, mut buf) = (0u64, buf);
            while !buf.is_empty() {
                match std::os::windows::fs::FileExt::seek_read(&self.0, buf, offset + done) {
                    Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Ok(n) => {
                        buf = &mut buf[n..];
                        done += n as u64;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(())
        }
    }

    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::write_all_at(&self.0, buf, offset)
        }
        #[cfg(windows)]
        {
            let (mut done, mut buf) = (0u64, buf);
            while !buf.is_empty() {
                match std::os::windows::fs::FileExt::seek_write(&self.0, buf, offset + done) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(n) => {
                        buf = &buf[n..];
                        done += n as u64;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(())
        }
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.0.set_len(len)
    }

    fn full_flush(&self) -> io::Result<()> {
        javelin_os::full_flush(&self.0)
    }
}

impl Disk for RealDisk {
    fn create_dir_all(&self, dir: &Path) -> io::Result<()> {
        fs::create_dir_all(dir)
    }

    fn list(&self, dir: &Path) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(dir)? {
            if let Ok(name) = entry?.file_name().into_string() {
                names.push(name);
            }
        }
        Ok(names)
    }

    fn open(&self, path: &Path, write: bool) -> io::Result<Arc<dyn DiskFile>> {
        let file = OpenOptions::new().read(true).write(write).open(path)?;
        Ok(Arc::new(RealFile(file)))
    }

    fn create_new(&self, path: &Path) -> io::Result<Arc<dyn DiskFile>> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        Ok(Arc::new(RealFile(file)))
    }

    fn open_or_create(&self, path: &Path) -> io::Result<Arc<dyn DiskFile>> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        Ok(Arc::new(RealFile(file)))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn flush_dir(&self, dir: &Path) -> io::Result<()> {
        javelin_os::flush_dir(dir)
    }

    fn try_lock(&self, path: &Path) -> io::Result<Option<Guard>> {
        Ok(javelin_os::FileLock::try_acquire(path)?.map(|lock| Box::new(lock) as Guard))
    }

    fn lock(&self, path: &Path) -> io::Result<Guard> {
        Ok(Box::new(javelin_os::FileLock::acquire(path)?))
    }
}
