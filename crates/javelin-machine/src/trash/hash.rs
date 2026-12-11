use std::{
    fs::{self, File, Metadata},
    io::{self, Read},
    path::Path,
};

use javelin_model::ContentId;
use sha2::{Digest, Sha256};

/// Bytes per read. Large enough that a 100k-file check is bound by the files, not the calls.
const CHUNK: usize = 1 << 20;

/// The content ID of the entry at `path`, which `meta` describes (from lstat). A symbolic
/// link's content is its exact target bytes, never followed; a file is read uncached.
pub fn content_of(path: &Path, meta: &Metadata) -> io::Result<ContentId> {
    if meta.file_type().is_symlink() {
        return Ok(ContentId::of(&link_bytes(&fs::read_link(path)?)));
    }
    hash_uncached(path)
}

#[cfg(unix)]
fn link_bytes(target: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    target.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
fn link_bytes(target: &Path) -> Vec<u8> {
    target.to_string_lossy().replace('\\', "/").into_bytes()
}

fn finish(hasher: Sha256) -> ContentId {
    ContentId::from_bytes(hasher.finalize().into())
}

fn hash_reader(mut reader: impl Read, buffer: &mut [u8]) -> io::Result<ContentId> {
    let mut hasher = Sha256::new();
    loop {
        match reader.read(buffer) {
            Ok(0) => return Ok(finish(hasher)),
            Ok(read) => hasher.update(&buffer[..read]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Hashes a regular file without filling the page cache, so a 100k-file byte check doesn't
/// evict the pages agents are working from.
pub fn hash_uncached(path: &Path) -> io::Result<ContentId> {
    hash_opened(&|direct: bool| {
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if direct {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_DIRECT);
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let _ = direct;
        options.open(path)
    })
    .map(|(id, _)| id)
}

/// The content ID of the entry `name` in `dir`, which `stat` describes, read without following
/// any link. None when the entry opened is not the one `stat` describes (it was replaced).
#[cfg(unix)]
pub(crate) fn content_at(
    dir: &crate::at::Dir,
    name: &std::ffi::OsStr,
    stat: &crate::at::Stat,
) -> io::Result<Option<ContentId>> {
    if stat.kind == crate::at::Kind::Symlink {
        return Ok(Some(ContentId::of(&link_bytes(&dir.read_link(name)?))));
    }
    let (id, file) = hash_opened(&|direct: bool| {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let extra = if direct { libc::O_DIRECT } else { 0 };
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let extra = {
            let _ = direct;
            0
        };
        dir.open_read(name, extra)
    })?;
    let opened = crate::at::fstat(&file)?;
    Ok((opened.dev == stat.dev && opened.ino == stat.ino).then_some(id))
}

#[cfg(not(unix))]
pub(crate) fn content_at(
    _dir: &crate::at::Dir,
    _name: &std::ffi::OsStr,
    _stat: &crate::at::Stat,
) -> io::Result<Option<ContentId>> {
    Err(crate::at::require("an anchored read").unwrap_err())
}

/// Opens with `open` (asked for an uncached descriptor first) and hashes. macOS: F_NOCACHE.
#[cfg(target_vendor = "apple")]
fn hash_opened(open: &dyn Fn(bool) -> io::Result<File>) -> io::Result<(ContentId, File)> {
    use std::os::fd::AsRawFd;
    let file = open(true)?;
    // SAFETY: the descriptor is open for the life of `file`; F_NOCACHE takes an int. A
    // filesystem that refuses it only costs cache, so the result is not checked.
    unsafe { libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1) };
    let id = hash_reader(&file, &mut vec![0; CHUNK])?;
    Ok((id, file))
}

/// Linux: O_DIRECT. A filesystem without it (tmpfs, some FUSE and network ones) refuses the
/// open or the read with EINVAL; then a buffered read drops its pages afterwards.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn hash_opened(open: &dyn Fn(bool) -> io::Result<File>) -> io::Result<(ContentId, File)> {
    use std::os::fd::AsRawFd;
    const ALIGN: usize = 4096;
    let direct = open(true);
    match direct {
        Ok(file) => {
            // O_DIRECT needs a buffer aligned to the logical block size; 4096 covers every
            // block size in use. Aligning inside a larger Vec needs no unsafe allocation.
            let mut buffer = vec![0u8; CHUNK + ALIGN];
            let start = buffer.as_ptr().align_offset(ALIGN);
            match hash_reader(&file, &mut buffer[start..start + CHUNK]) {
                Err(error) if error.raw_os_error() == Some(libc::EINVAL) => {}
                Err(error) => return Err(error),
                Ok(id) => return Ok((id, file)),
            }
        }
        Err(error) if error.raw_os_error() == Some(libc::EINVAL) => {}
        Err(error) => return Err(error),
    }
    let file = open(false)?;
    let id = hash_reader(&file, &mut vec![0; CHUNK])?;
    // SAFETY: the descriptor is open for the life of `file`. Dropping pages is advice only.
    unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    Ok((id, file))
}

/// Elsewhere (Windows today): a plain read.
#[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
fn hash_opened(open: &dyn Fn(bool) -> io::Result<File>) -> io::Result<(ContentId, File)> {
    let file = open(false)?;
    let id = hash_reader(&file, &mut vec![0; CHUNK])?;
    Ok((id, file))
}

/// Lowers this thread's disk priority until dropped, so the drainer's deletes and reads yield
/// to the agents' I/O: IOPOL_THROTTLE on macOS, the idle I/O class on Linux. Elsewhere it does
/// nothing. The previous priority is restored on drop, since the caller may reuse the thread.
pub struct LowPriority {
    #[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
    previous: Option<libc::c_int>,
}

#[cfg(target_vendor = "apple")]
mod iopolicy {
    use std::ffi::c_int;

    pub const TYPE_DISK: c_int = 0;
    pub const SCOPE_THREAD: c_int = 1;
    pub const THROTTLE: c_int = 3;

    unsafe extern "C" {
        pub fn setiopolicy_np(iotype: c_int, scope: c_int, policy: c_int) -> c_int;
        pub fn getiopolicy_np(iotype: c_int, scope: c_int) -> c_int;
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod ioprio {
    pub const WHO_PROCESS: libc::c_long = 1;
    pub const CLASS_IDLE: libc::c_long = 3;
    pub const CLASS_SHIFT: libc::c_long = 13;
}

impl LowPriority {
    pub fn enter() -> Self {
        #[cfg(target_vendor = "apple")]
        {
            use iopolicy::*;
            // SAFETY: plain calls on this thread's own policy, with constant arguments.
            let previous = unsafe { getiopolicy_np(TYPE_DISK, SCOPE_THREAD) };
            let set = unsafe { setiopolicy_np(TYPE_DISK, SCOPE_THREAD, THROTTLE) };
            Self {
                previous: (previous >= 0 && set == 0).then_some(previous),
            }
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            use ioprio::*;
            // SAFETY: ioprio_get/ioprio_set take plain integers; who 0 is the calling thread.
            let previous = unsafe { libc::syscall(libc::SYS_ioprio_get, WHO_PROCESS, 0) };
            let set = unsafe {
                libc::syscall(
                    libc::SYS_ioprio_set,
                    WHO_PROCESS,
                    0,
                    CLASS_IDLE << CLASS_SHIFT,
                )
            };
            Self {
                previous: (previous >= 0 && set == 0).then_some(previous as libc::c_int),
            }
        }
        #[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
        {
            Self {}
        }
    }
}

impl Drop for LowPriority {
    fn drop(&mut self) {
        #[cfg(target_vendor = "apple")]
        if let Some(previous) = self.previous {
            // SAFETY: restores this thread's own policy to the value read before.
            unsafe {
                iopolicy::setiopolicy_np(iopolicy::TYPE_DISK, iopolicy::SCOPE_THREAD, previous)
            };
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if let Some(previous) = self.previous {
            // SAFETY: restores this thread's own I/O priority to the value read before.
            unsafe {
                libc::syscall(
                    libc::SYS_ioprio_set,
                    ioprio::WHO_PROCESS,
                    0,
                    previous as libc::c_long,
                )
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uncached_hashes_equal_the_plain_hash_at_every_size() {
        let dir = tempfile::tempdir().unwrap();
        for size in [0, 1, 4095, 4096, 4097, CHUNK, CHUNK + 1, 3 * CHUNK + 17] {
            let bytes: Vec<u8> = (0..size).map(|i| (i * 31 % 251) as u8).collect();
            let path = dir.path().join(format!("f{size}"));
            fs::write(&path, &bytes).unwrap();
            let meta = fs::symlink_metadata(&path).unwrap();
            assert_eq!(
                content_of(&path, &meta).unwrap(),
                ContentId::of(&bytes),
                "{size}"
            );
        }
        let _low = LowPriority::enter();
        assert_eq!(
            hash_uncached(&dir.path().join("f1")).unwrap(),
            ContentId::of(&[0])
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_hashes_as_its_target_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("../elsewhere/x", &link).unwrap();
        let meta = fs::symlink_metadata(&link).unwrap();
        assert_eq!(
            content_of(&link, &meta).unwrap(),
            ContentId::of(b"../elsewhere/x")
        );
    }
}
