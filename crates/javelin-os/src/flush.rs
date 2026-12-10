use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::Path,
};

/// Flushes a file to stable storage: after this returns, its bytes survive power loss.
///
/// macOS: `F_FULLFSYNC`, because `fsync` there leaves data in the drive's cache. A filesystem
/// that doesn't support it (some network and FAT volumes) falls back to `fsync`, the most it
/// offers. Elsewhere: `fsync`.
pub fn full_flush(file: &File) -> io::Result<()> {
    #[cfg(target_vendor = "apple")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: the descriptor is open for the life of `file`; F_FULLFSYNC takes no argument.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ENOTSUP | libc::ENOTTY | libc::EINVAL | libc::ENODEV) => file.sync_all(),
            _ => Err(error),
        }
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        file.sync_all()
    }
}

/// Flushes a folder, making a create, rename or unlink inside it survive power loss. Windows
/// has no folder flush; there the rename itself is journaled by NTFS and ReFS.
pub fn flush_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        full_flush(&File::open(dir)?)
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

/// Replaces `path` with `bytes` so a reader sees the old file or the new one, never a mix,
/// even across a kill. With `durable`, the new file and its folder are fully flushed before
/// returning, so it also survives power loss.
///
/// The temporary name is unique per process and call, so concurrent writers never share one;
/// the last rename wins.
pub fn write_atomic(path: &Path, bytes: &[u8], durable: bool) -> io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);

    let dir = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let mut temp_name = name.to_os_string();
    temp_name.push(format!(
        ".tmp.{}.{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let temp = dir.join(temp_name);
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        if durable {
            full_flush(&file)?;
        }
        drop(file);
        fs::rename(&temp, path)?;
        if durable {
            flush_dir(dir)?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_atomic_replaces_whole_files_and_leaves_no_temporaries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record.json");
        write_atomic(&path, b"one", false).unwrap();
        write_atomic(&path, b"two, durable", true).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two, durable");
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["record.json"]);
    }

    #[test]
    fn write_atomic_into_a_missing_folder_fails_and_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(write_atomic(&dir.path().join("absent/x"), b"x", true).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn full_flush_and_flush_dir_succeed_on_a_real_volume() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        let mut file = File::create(&path).unwrap();
        file.write_all(b"bytes").unwrap();
        full_flush(&file).unwrap();
        flush_dir(dir.path()).unwrap();
    }
}
