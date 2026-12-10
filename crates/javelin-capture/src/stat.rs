//! The stat data a scan compares (vcs.md section 7, "Full scans"): size, mtime, ctime and
//! inode, plus the mode bits that carry the file type and the executable bit. A scan reads
//! these and nothing else for a file it does not have to hash.

use std::{fs, io, path::Path};

use serde::{Deserialize, Serialize};

/// A file whose timestamps are this close to the moment its stat was written down is hashed
/// again even when the stat matches: a same-size rewrite inside one timestamp tick, or a tool
/// that restores old timestamps, leaves the stat unchanged.
pub const RACY_NS: i64 = 2_000_000_000;

/// One entry's metadata. Timestamps are nanoseconds since the Unix epoch.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct Stat {
    pub size: u64,
    pub mtime: i64,
    /// Inode change time on Unix; ChangeTime on Windows, which NTFS and ReFS advance on every
    /// write (creation time never changes on a rewrite, so it would hide one).
    pub ctime: i64,
    /// Zero on Windows, where std exposes no stable file index.
    pub ino: u64,
    /// The full st_mode on Unix; the file attributes on Windows.
    pub mode: u32,
}

impl Stat {
    /// True when both timestamps are older than 2 s before `recorded`, the moment this stat
    /// was written down. Only such a stat may vouch for content without hashing.
    pub fn settled_at(&self, recorded: i64) -> bool {
        self.mtime < recorded - RACY_NS && self.ctime < recorded - RACY_NS
    }

    /// The owner-execute bit. Windows has none, so it answers false there and callers keep
    /// the mode they already know.
    pub fn executable(&self) -> bool {
        cfg!(unix) && self.mode & 0o100 != 0
    }
}

/// What a directory entry is, read without following a symlink.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    File,
    Symlink,
    Dir,
    /// A socket, fifo or device: never captured.
    Other,
}

impl Kind {
    pub(crate) fn of(kind: fs::FileType) -> Self {
        if kind.is_symlink() {
            Self::Symlink
        } else if kind.is_dir() {
            Self::Dir
        } else if kind.is_file() {
            Self::File
        } else {
            Self::Other
        }
    }
}

/// Now, in nanoseconds since the Unix epoch.
pub fn now_ns() -> i64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(since) => since.as_nanos() as i64,
        Err(before) => -(before.duration().as_nanos() as i64),
    }
}

#[cfg(unix)]
pub(crate) fn from_metadata(meta: &fs::Metadata) -> Stat {
    use std::os::unix::fs::MetadataExt;
    Stat {
        size: meta.len(),
        mtime: meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
        ctime: meta.ctime() * 1_000_000_000 + meta.ctime_nsec(),
        ino: meta.ino(),
        mode: meta.mode(),
    }
}

/// The stat of `path` itself, never what a final symlink points to.
pub fn lstat(path: &Path) -> io::Result<(Kind, Stat)> {
    let meta = fs::symlink_metadata(path)?;
    let kind = Kind::of(meta.file_type());
    #[cfg(unix)]
    {
        Ok((kind, from_metadata(&meta)))
    }
    #[cfg(windows)]
    {
        if matches!(kind, Kind::File | Kind::Symlink) {
            Ok((kind, windows::stat_path(path)?))
        } else {
            Ok((kind, Stat::default()))
        }
    }
}

/// The stat of an entry a directory listing returned. Unix answers from the listing's
/// fstatat; Windows listings omit ChangeTime, so the entry is opened for attributes only.
pub(crate) fn of_entry(entry: &fs::DirEntry) -> io::Result<Stat> {
    #[cfg(unix)]
    {
        Ok(from_metadata(&entry.metadata()?))
    }
    #[cfg(windows)]
    {
        windows::stat_path(&entry.path())
    }
}

/// The stat of an open file.
pub(crate) fn of_file(file: &fs::File) -> io::Result<Stat> {
    #[cfg(unix)]
    {
        Ok(from_metadata(&file.metadata()?))
    }
    #[cfg(windows)]
    {
        windows::stat_file(file)
    }
}

#[cfg(windows)]
mod windows {
    use std::{ffi::c_void, fs, io, os::windows::io::AsRawHandle, path::Path};

    use super::Stat;

    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_BASIC_INFO: i32 = 0;

    /// FILE_BASIC_INFO: four FILETIMEs, then the attributes.
    #[repr(C)]
    #[derive(Default)]
    struct BasicInfo {
        creation: i64,
        access: i64,
        write: i64,
        change: i64,
        attributes: u32,
    }

    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            file: *mut c_void,
            class: i32,
            info: *mut c_void,
            size: u32,
        ) -> i32;
    }

    /// FILETIME counts 100 ns intervals from 1601-01-01.
    fn filetime_ns(ticks: i64) -> i64 {
        (ticks - 116_444_736_000_000_000).saturating_mul(100)
    }

    pub(super) fn stat_path(path: &Path) -> io::Result<Stat> {
        use std::os::windows::fs::OpenOptionsExt;
        // Attribute access takes no data access, so it never conflicts with a writer.
        let file = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        stat_file(&file)
    }

    pub(super) fn stat_file(file: &fs::File) -> io::Result<Stat> {
        let mut info = BasicInfo::default();
        // SAFETY: the handle is open for the life of `file`, and `info` is a writable
        // FILE_BASIC_INFO of exactly the size passed.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FILE_BASIC_INFO,
                (&raw mut info).cast(),
                size_of::<BasicInfo>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let size = file.metadata()?.len();
        Ok(Stat {
            size,
            mtime: filetime_ns(info.write),
            ctime: filetime_ns(info.change),
            ino: 0,
            mode: info.attributes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stat_is_settled_only_two_seconds_after_both_timestamps() {
        let stat = Stat {
            mtime: 10 * RACY_NS,
            ctime: 10 * RACY_NS,
            ..Stat::default()
        };
        assert!(!stat.settled_at(11 * RACY_NS));
        assert!(stat.settled_at(11 * RACY_NS + 1));
        let late_ctime = Stat {
            ctime: 11 * RACY_NS,
            ..stat
        };
        assert!(!late_ctime.settled_at(11 * RACY_NS + 1));
    }

    #[test]
    fn lstat_never_follows_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f"), b"abc").unwrap();
        let (kind, stat) = lstat(&dir.path().join("f")).unwrap();
        assert_eq!((kind, stat.size), (Kind::File, 3));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("f", dir.path().join("l")).unwrap();
            assert_eq!(lstat(&dir.path().join("l")).unwrap().0, Kind::Symlink);
        }
    }
}
