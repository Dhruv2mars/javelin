//! Root-anchored file operations (vcs.md section 4: nothing outside the Layer folder and the
//! machine's Javelin folder is ever read for deletion, moved or written). Every write, move and
//! delete under a Layer, a stash, a staging folder or the trash goes through a [`Dir`]: a
//! descriptor for a trusted root, and each parent component below it opened relative to its own
//! parent with no-follow. A symbolic link or a file where a folder belongs is refused, so a link
//! in a Layer (or a `..` or an absolute path in a record) can never redirect an operation
//! outside the root. The leaf entry itself may be a link: it is moved or removed as a link,
//! never followed.
//!
//! Where the platform has no such calls (Windows today) every operation answers `Unsupported`,
//! and callers check [`supported`] before they change anything.

use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io,
    path::{Component, Path, PathBuf},
};

use crate::trash::Identity;

/// True where every operation here works (macOS and Linux).
pub const fn supported() -> bool {
    cfg!(any(
        target_vendor = "apple",
        target_os = "linux",
        target_os = "android"
    ))
}

/// Refuses, before anything changes, where the platform can't do what `what` needs.
pub fn require(what: &str) -> io::Result<()> {
    if supported() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "{what} needs root-anchored moves and atomic exchange, which this platform lacks"
            ),
        ))
    }
}

/// What an entry is, never following a link.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Other,
}

/// An entry's stat data, read without following a link.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Stat {
    pub dev: u64,
    pub ino: u64,
    pub kind: Kind,
    /// Permission bits.
    pub mode: u32,
    pub size: u64,
    pub mtime: (i64, i64),
    pub ctime: (i64, i64),
    pub born: Option<(u64, u32)>,
}

impl Stat {
    pub fn identity(&self) -> Identity {
        Identity {
            dev: self.dev,
            ino: self.ino,
            born: self.born,
        }
    }

    pub fn is_dir(&self) -> bool {
        self.kind == Kind::Dir
    }
}

/// True for the errors a refused parent gives: a link or a file where a folder belongs.
pub fn blocked(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::NotADirectory | io::ErrorKind::AlreadyExists
    ) {
        return true;
    }
    #[cfg(unix)]
    {
        matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR))
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn normal(rel: &Path) -> io::Result<Vec<&OsStr>> {
    let mut names = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(name) => names.push(name),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} is not a plain relative path", rel.display()),
                ));
            }
        }
    }
    if names.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "an empty relative path",
        ));
    }
    Ok(names)
}

/// The path of `path` relative to `root`, if it lies strictly inside it as plain components.
/// Lexical only; opening it through a [`Dir`] then refuses links on the way.
pub fn inside(root: &Path, path: &Path) -> Option<PathBuf> {
    let rel = path.strip_prefix(root).ok()?;
    normal(rel).ok()?;
    Some(rel.to_path_buf())
}

/// An open folder: a trusted root, or a folder opened below one.
#[derive(Debug)]
pub struct Dir {
    #[cfg(unix)]
    fd: std::os::fd::OwnedFd,
    /// For messages and reports only; no operation uses it.
    path: PathBuf,
}

impl Dir {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The folder `rel` names below this one, each component opened with no-follow,
    /// creating missing ones when `create` is set.
    pub fn walk(&self, rel: &Path, create: bool) -> io::Result<Dir> {
        let mut names = normal(rel)?.into_iter();
        let first = names.next().expect("normal paths are never empty");
        let mut dir = self.child(first, create)?;
        for name in names {
            dir = dir.child(name, create)?;
        }
        Ok(dir)
    }

    fn child(&self, name: &OsStr, create: bool) -> io::Result<Dir> {
        match self.open_dir(name) {
            Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                match self.mkdir(name) {
                    Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                        return Err(error);
                    }
                    _ => {}
                }
                self.open_dir(name)
            }
            other => other,
        }
    }

    /// The folder holding `rel` (opened as [`Dir::walk`] does) and `rel`'s last name.
    pub fn parent<'a>(&self, rel: &'a Path, create: bool) -> io::Result<(Dir, &'a OsStr)> {
        let names = normal(rel)?;
        let leaf = *names.last().expect("normal paths are never empty");
        let dir = match rel.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            Some(parent) => self.walk(parent, create)?,
            None => self.try_clone()?,
        };
        Ok((dir, leaf))
    }

    /// Stat data for `rel` below this folder, or None if nothing is there (or a parent is
    /// missing). A refused parent is an error.
    pub fn stat_rel(&self, rel: &Path) -> io::Result<Option<Stat>> {
        match self.parent(rel, false) {
            Ok((dir, name)) => dir.stat(name),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::{
        ffi::CString,
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::ffi::{OsStrExt, OsStringExt},
        },
    };

    fn c(name: &OsStr) -> io::Result<CString> {
        CString::new(name.as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a name holds a NUL byte"))
    }

    fn check(result: libc::c_int) -> io::Result<()> {
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    const DIR_FLAGS: libc::c_int =
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

    fn owned(fd: libc::c_int) -> io::Result<OwnedFd> {
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            // SAFETY: a descriptor just returned by open(2) or openat(2), owned by no one else.
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        }
    }

    #[cfg(target_os = "linux")]
    fn statx(dirfd: libc::c_int, name: &CString, flags: libc::c_int) -> io::Result<Stat> {
        // SAFETY: plain data; all-zero bytes are a valid value.
        let mut buf: libc::statx = unsafe { std::mem::zeroed() };
        // SAFETY: a NUL-terminated name and a writable statx buffer, both outliving the call.
        check(unsafe {
            libc::statx(
                dirfd,
                name.as_ptr(),
                flags | libc::AT_SYMLINK_NOFOLLOW,
                libc::STATX_BASIC_STATS | libc::STATX_BTIME,
                &mut buf,
            )
        })?;
        let kind = match u32::from(buf.stx_mode) & libc::S_IFMT {
            libc::S_IFREG => Kind::File,
            libc::S_IFDIR => Kind::Dir,
            libc::S_IFLNK => Kind::Symlink,
            _ => Kind::Other,
        };
        Ok(Stat {
            dev: libc::makedev(buf.stx_dev_major, buf.stx_dev_minor),
            ino: buf.stx_ino,
            kind,
            mode: u32::from(buf.stx_mode) & 0o7777,
            size: buf.stx_size,
            mtime: (buf.stx_mtime.tv_sec, i64::from(buf.stx_mtime.tv_nsec)),
            ctime: (buf.stx_ctime.tv_sec, i64::from(buf.stx_ctime.tv_nsec)),
            born: (buf.stx_mask & libc::STATX_BTIME != 0)
                .then(|| u64::try_from(buf.stx_btime.tv_sec).ok())
                .flatten()
                .map(|secs| (secs, buf.stx_btime.tv_nsec)),
        })
    }

    #[cfg(not(target_os = "linux"))]
    // The libc field types differ by platform; on some the casts are no-ops.
    #[allow(clippy::unnecessary_cast)]
    fn from_stat(st: &libc::stat) -> Stat {
        let kind = match st.st_mode & libc::S_IFMT {
            libc::S_IFREG => Kind::File,
            libc::S_IFDIR => Kind::Dir,
            libc::S_IFLNK => Kind::Symlink,
            _ => Kind::Other,
        };
        #[cfg(target_vendor = "apple")]
        let (dev, born) = (
            // libproc reports a 32-bit device; keep the same form everywhere.
            u64::from(st.st_dev as u32),
            u64::try_from(st.st_birthtime)
                .ok()
                .map(|secs| (secs, st.st_birthtime_nsec as u32)),
        );
        #[cfg(not(target_vendor = "apple"))]
        let (dev, born) = (st.st_dev as u64, None);
        Stat {
            dev,
            ino: st.st_ino as u64,
            kind,
            mode: u32::from(st.st_mode) & 0o7777,
            size: st.st_size as u64,
            mtime: (st.st_mtime as i64, st.st_mtime_nsec as i64),
            ctime: (st.st_ctime as i64, st.st_ctime_nsec as i64),
            born,
        }
    }

    fn stat_at(dirfd: libc::c_int, name: &CString, empty: bool) -> io::Result<Stat> {
        #[cfg(target_os = "linux")]
        {
            statx(dirfd, name, if empty { libc::AT_EMPTY_PATH } else { 0 })
        }
        #[cfg(not(target_os = "linux"))]
        {
            // SAFETY: plain data; all-zero bytes are a valid value.
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if empty {
                // SAFETY: an open descriptor and a writable stat buffer.
                check(unsafe { libc::fstat(dirfd, &mut st) })?;
            } else {
                // SAFETY: a NUL-terminated name and a writable stat buffer, both outliving the
                // call; AT_SYMLINK_NOFOLLOW never follows a link.
                check(unsafe {
                    libc::fstatat(dirfd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW)
                })?;
            }
            Ok(from_stat(&st))
        }
    }

    /// Stat data for a trusted path, never following its last component.
    pub fn lstat(path: &Path) -> io::Result<Option<Stat>> {
        match stat_at(libc::AT_FDCWD, &c(path.as_os_str())?, false) {
            Ok(stat) => Ok(Some(stat)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Stat data for an open file.
    pub fn fstat(file: &File) -> io::Result<Stat> {
        stat_at(file.as_raw_fd(), &CString::default(), true)
    }

    #[cfg(target_vendor = "apple")]
    fn rename_flags(
        from: &Dir,
        from_name: &CString,
        to: &Dir,
        to_name: &CString,
        flags: libc::c_uint,
    ) -> io::Result<()> {
        // SAFETY: open descriptors and NUL-terminated names that outlive the call.
        check(unsafe {
            libc::renameatx_np(
                from.fd.as_raw_fd(),
                from_name.as_ptr(),
                to.fd.as_raw_fd(),
                to_name.as_ptr(),
                flags,
            )
        })
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn rename_flags(
        from: &Dir,
        from_name: &CString,
        to: &Dir,
        to_name: &CString,
        flags: libc::c_uint,
    ) -> io::Result<()> {
        // SAFETY: open descriptors and NUL-terminated names that outlive the call.
        check(unsafe {
            libc::renameat2(
                from.fd.as_raw_fd(),
                from_name.as_ptr(),
                to.fd.as_raw_fd(),
                to_name.as_ptr(),
                flags,
            )
        })
    }

    #[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
    fn rename_flags(
        _from: &Dir,
        _from_name: &CString,
        _to: &Dir,
        _to_name: &CString,
        _flags: libc::c_uint,
    ) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    #[cfg(target_vendor = "apple")]
    const NOREPLACE: libc::c_uint = libc::RENAME_EXCL;
    #[cfg(target_vendor = "apple")]
    const EXCHANGE: libc::c_uint = libc::RENAME_SWAP;
    #[cfg(not(target_vendor = "apple"))]
    const NOREPLACE: libc::c_uint = 1;
    #[cfg(not(target_vendor = "apple"))]
    const EXCHANGE: libc::c_uint = 2;

    impl Dir {
        /// Opens a trusted root. Links in its ancestors are followed (the path comes from the
        /// machine's own layout); the root itself must be a folder, not a link.
        pub fn open(path: &Path) -> io::Result<Dir> {
            let name = c(path.as_os_str())?;
            // SAFETY: a NUL-terminated path that outlives the call.
            let fd = owned(unsafe { libc::open(name.as_ptr(), DIR_FLAGS) })?;
            Ok(Dir {
                fd,
                path: path.to_path_buf(),
            })
        }

        /// Opens the root, creating it (and its trusted ancestors) if missing.
        pub fn create(path: &Path) -> io::Result<Dir> {
            std::fs::create_dir_all(path)?;
            Dir::open(path)
        }

        pub fn try_clone(&self) -> io::Result<Dir> {
            Ok(Dir {
                fd: self.fd.try_clone()?,
                path: self.path.clone(),
            })
        }

        /// The folder `name` in this one, refusing a link or a file.
        pub fn open_dir(&self, name: &OsStr) -> io::Result<Dir> {
            let cname = c(name)?;
            // SAFETY: an open descriptor and a NUL-terminated name that outlive the call.
            let fd =
                owned(unsafe { libc::openat(self.fd.as_raw_fd(), cname.as_ptr(), DIR_FLAGS) })?;
            Ok(Dir {
                fd,
                path: self.path.join(name),
            })
        }

        pub fn stat(&self, name: &OsStr) -> io::Result<Option<Stat>> {
            match stat_at(self.fd.as_raw_fd(), &c(name)?, false) {
                Ok(stat) => Ok(Some(stat)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            }
        }

        /// This folder's own stat data.
        pub fn stat_self(&self) -> io::Result<Stat> {
            stat_at(self.fd.as_raw_fd(), &CString::default(), true)
        }

        /// The names in this folder, without "." and "..".
        pub fn list(&self) -> io::Result<Vec<OsString>> {
            let dot = c(OsStr::new("."))?;
            // A fresh descriptor: fdopendir takes ownership and reads from its offset.
            // SAFETY: an open descriptor and a NUL-terminated name.
            let fd = owned(unsafe { libc::openat(self.fd.as_raw_fd(), dot.as_ptr(), DIR_FLAGS) })?;
            use std::os::fd::IntoRawFd;
            let raw = fd.into_raw_fd();
            // SAFETY: \`raw\` is an open folder descriptor; on success the stream owns it.
            let stream = unsafe { libc::fdopendir(raw) };
            if stream.is_null() {
                let error = io::Error::last_os_error();
                // SAFETY: fdopendir failed, so the descriptor is still ours to close.
                unsafe { libc::close(raw) };
                return Err(error);
            }
            let mut names = Vec::new();
            let result = loop {
                clear_errno();
                // SAFETY: an open stream; the entry is read before the next call.
                let entry = unsafe { libc::readdir(stream) };
                if entry.is_null() {
                    let error = io::Error::last_os_error();
                    break match error.raw_os_error() {
                        Some(0) | None => Ok(()),
                        _ => Err(error),
                    };
                }
                // SAFETY: d_name is a NUL-terminated name inside the entry.
                let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
                let bytes = name.to_bytes();
                if bytes != b"." && bytes != b".." {
                    names.push(OsString::from_vec(bytes.to_vec()));
                }
            };
            // SAFETY: closes the stream and its descriptor, once.
            unsafe { libc::closedir(stream) };
            result.map(|()| names)
        }

        pub fn mkdir(&self, name: &OsStr) -> io::Result<()> {
            let name = c(name)?;
            // SAFETY: an open descriptor and a NUL-terminated name.
            check(unsafe { libc::mkdirat(self.fd.as_raw_fd(), name.as_ptr(), 0o777) })
        }

        /// Removes one file, link or empty folder.
        pub fn remove(&self, name: &OsStr, dir: bool) -> io::Result<()> {
            let name = c(name)?;
            let flags = if dir { libc::AT_REMOVEDIR } else { 0 };
            // SAFETY: an open descriptor and a NUL-terminated name.
            check(unsafe { libc::unlinkat(self.fd.as_raw_fd(), name.as_ptr(), flags) })
        }

        /// Moves `name` to `to/to_name`, failing with `AlreadyExists` rather than replacing.
        pub fn rename_new(&self, name: &OsStr, to: &Dir, to_name: &OsStr) -> io::Result<()> {
            rename_flags(self, &c(name)?, to, &c(to_name)?, NOREPLACE)
        }

        /// Moves `name` to `to/to_name`, replacing what is there. Only for Javelin's own control
        /// files (a marker's temporary copy over the marker).
        pub fn rename_replace(&self, name: &OsStr, to: &Dir, to_name: &OsStr) -> io::Result<()> {
            let (from, to_c) = (c(name)?, c(to_name)?);
            // SAFETY: open descriptors and NUL-terminated names that outlive the call.
            check(unsafe {
                libc::renameat(
                    self.fd.as_raw_fd(),
                    from.as_ptr(),
                    to.fd.as_raw_fd(),
                    to_c.as_ptr(),
                )
            })
        }

        /// The folder as an open file, for calls that take a descriptor (fchmod, fchflags).
        pub fn as_file(&self) -> io::Result<File> {
            Ok(File::from(self.fd.try_clone()?))
        }

        /// Swaps `name` with `other/other_name` in one step; neither is ever missing.
        pub fn exchange(&self, name: &OsStr, other: &Dir, other_name: &OsStr) -> io::Result<()> {
            rename_flags(self, &c(name)?, other, &c(other_name)?, EXCHANGE)
        }

        /// Opens a file for reading, never following a link (a link is refused).
        pub fn open_read(&self, name: &OsStr, extra: libc::c_int) -> io::Result<File> {
            let name = c(name)?;
            // SAFETY: an open descriptor and a NUL-terminated name. O_NONBLOCK keeps a FIFO
            // from blocking the open; regular files read the same either way.
            let fd = owned(unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK | extra,
                )
            })?;
            Ok(File::from(fd))
        }

        /// Creates a new file, failing if anything is at the name.
        pub fn create_new(&self, name: &OsStr) -> io::Result<File> {
            let name = c(name)?;
            // SAFETY: an open descriptor and a NUL-terminated name.
            let fd = owned(unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o666 as libc::c_uint,
                )
            })?;
            Ok(File::from(fd))
        }

        pub fn read_link(&self, name: &OsStr) -> io::Result<PathBuf> {
            let name = c(name)?;
            let mut buffer = vec![0u8; 4096];
            loop {
                // SAFETY: an open descriptor, a NUL-terminated name and a writable buffer of
                // the length passed.
                let read = unsafe {
                    libc::readlinkat(
                        self.fd.as_raw_fd(),
                        name.as_ptr(),
                        buffer.as_mut_ptr().cast(),
                        buffer.len(),
                    )
                };
                if read < 0 {
                    return Err(io::Error::last_os_error());
                }
                let read = read as usize;
                if read < buffer.len() {
                    buffer.truncate(read);
                    return Ok(PathBuf::from(OsString::from_vec(buffer)));
                }
                buffer.resize(buffer.len() * 2, 0);
            }
        }

        /// Sets the permission bits of `name`, never following a link.
        pub fn chmod(&self, name: &OsStr, mode: u32) -> io::Result<()> {
            let name = c(name)?;
            // SAFETY: an open descriptor and a NUL-terminated name.
            check(unsafe {
                libc::fchmodat(
                    self.fd.as_raw_fd(),
                    name.as_ptr(),
                    mode as libc::mode_t,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            })
        }

        /// Flushes the folder, so a create, rename or unlink in it survives power loss.
        pub fn sync(&self) -> io::Result<()> {
            javelin_os::full_flush(&File::from(self.fd.try_clone()?))
        }
    }

    fn clear_errno() {
        #[cfg(target_vendor = "apple")]
        // SAFETY: this thread's errno slot, valid for the thread's life.
        unsafe {
            *libc::__error() = 0
        };
        #[cfg(any(target_os = "linux", target_os = "android"))]
        // SAFETY: this thread's errno slot, valid for the thread's life.
        unsafe {
            *libc::__errno_location() = 0
        };
    }
}

#[cfg(not(unix))]
mod imp {
    use super::*;

    fn unsupported<T>() -> io::Result<T> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "root-anchored file operations are not available on this platform",
        ))
    }

    pub fn lstat(_path: &Path) -> io::Result<Option<Stat>> {
        unsupported()
    }

    pub fn fstat(_file: &File) -> io::Result<Stat> {
        unsupported()
    }

    impl Dir {
        pub fn open(_path: &Path) -> io::Result<Dir> {
            unsupported()
        }
        pub fn create(_path: &Path) -> io::Result<Dir> {
            unsupported()
        }
        pub fn try_clone(&self) -> io::Result<Dir> {
            unsupported()
        }
        pub fn open_dir(&self, _name: &OsStr) -> io::Result<Dir> {
            unsupported()
        }
        pub fn stat(&self, _name: &OsStr) -> io::Result<Option<Stat>> {
            unsupported()
        }
        pub fn stat_self(&self) -> io::Result<Stat> {
            unsupported()
        }
        pub fn list(&self) -> io::Result<Vec<OsString>> {
            unsupported()
        }
        pub fn mkdir(&self, _name: &OsStr) -> io::Result<()> {
            unsupported()
        }
        pub fn remove(&self, _name: &OsStr, _dir: bool) -> io::Result<()> {
            unsupported()
        }
        pub fn rename_new(&self, _name: &OsStr, _to: &Dir, _to_name: &OsStr) -> io::Result<()> {
            unsupported()
        }
        pub fn exchange(&self, _name: &OsStr, _other: &Dir, _other_name: &OsStr) -> io::Result<()> {
            unsupported()
        }
        pub fn rename_replace(&self, _name: &OsStr, _to: &Dir, _to_name: &OsStr) -> io::Result<()> {
            unsupported()
        }
        pub fn as_file(&self) -> io::Result<File> {
            unsupported()
        }
        pub fn open_read(&self, _name: &OsStr, _extra: i32) -> io::Result<File> {
            unsupported()
        }
        pub fn create_new(&self, _name: &OsStr) -> io::Result<File> {
            unsupported()
        }
        pub fn read_link(&self, _name: &OsStr) -> io::Result<PathBuf> {
            unsupported()
        }
        pub fn chmod(&self, _name: &OsStr, _mode: u32) -> io::Result<()> {
            unsupported()
        }
        pub fn sync(&self) -> io::Result<()> {
            unsupported()
        }
    }
}

pub use imp::{fstat, lstat};

impl Dir {
    /// Writes Javelin's own control file `name` whole: a new temporary file, flushed, then
    /// renamed over the old one.
    pub fn write_control(&self, name: &OsStr, bytes: &[u8]) -> io::Result<()> {
        use std::io::Write;
        let mut temp = name.to_os_string();
        temp.push(format!(".tmp.{}", std::process::id()));
        match self.remove(&temp, false) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let result = (|| {
            let mut file = self.create_new(&temp)?;
            file.write_all(bytes)?;
            javelin_os::full_flush(&file)?;
            drop(file);
            self.rename_replace(&temp, self, name)?;
            self.sync()
        })();
        if result.is_err() {
            let _ = self.remove(&temp, false);
        }
        result
    }
}

#[cfg(all(test, unix))]
mod tests;

/// Where the anchored operations are missing (Windows, until its tier is built), the trash,
/// hibernation and scope changes refuse before they touch anything. Their own scenario tests
/// run only where the operations exist.
#[cfg(all(test, not(unix)))]
mod refusal {
    use std::io::ErrorKind;

    use crate::{
        procs::Uninspectable,
        trash::{DrainOptions, NoLoad, Trash},
    };

    #[test]
    fn the_trash_refuses_where_anchored_moves_are_missing() {
        assert!(!super::supported());
        assert_eq!(
            super::require("a test").unwrap_err().kind(),
            ErrorKind::Unsupported
        );
        let dir = tempfile::tempdir().unwrap();
        let trash = Trash::open(&dir.path().join("trash"), &dir.path().join("records")).unwrap();
        let options = DrainOptions::new(Uninspectable::OtherUsersIgnored);
        let refused = trash.drain(&options, &NoLoad, &mut |_| {}).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Unsupported);
    }
}
