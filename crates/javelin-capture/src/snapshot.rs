//! Taking a file's content for a save so that a concurrent writer can never give a torn one
//! (vcs.md section 8, "Save": clone or snapshot the file, hash it, then append).
//!
//! Where the volume clones (APFS clonefile, Linux FICLONE on XFS and btrfs), the file is
//! cloned into the control folder between two stats of the original. A clone shares the
//! file's blocks at one instant and is serialized against write calls, so it holds a state
//! the file really had; the two equal stats prove no write began in between, so that state
//! belongs to the recorded stat. Elsewhere the file is read between two stats, retried when
//! they differ, and reported uncertain after three tries.

use std::{
    borrow::Cow,
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use javelin_model::{ContentId, Mode};
use sha2::{Digest, Sha256};

use crate::stat::{self, Kind, Stat};

/// Reads of one file before it is reported uncertain.
pub const ATTEMPTS: usize = 3;
/// Snapshots up to this size are held in memory; larger ones stay a private file in the
/// control folder until they are saved or stashed.
const IN_MEMORY: u64 = 4 << 20;

static CLONE_UNSUPPORTED: AtomicBool = AtomicBool::new(false);
static NEXT: AtomicU64 = AtomicU64::new(0);

/// A private file under the control folder, removed when dropped unless kept.
#[derive(Debug)]
pub(crate) struct Scratch(Option<PathBuf>);

impl Scratch {
    fn new(dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        Ok(Self(Some(dir.join(format!(
            "snap.{}.{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )))))
    }

    pub(crate) fn path(&self) -> &Path {
        self.0.as_deref().unwrap_or(Path::new(""))
    }

    /// Hands the file over; it is no longer removed on drop.
    pub(crate) fn keep(mut self) -> PathBuf {
        self.0.take().unwrap_or_default()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

#[derive(Debug)]
pub(crate) enum Data {
    Bytes(Vec<u8>),
    File(Scratch),
}

/// One file's content at one instant, with the stat it had then.
#[derive(Debug)]
pub(crate) struct Snapshot {
    pub stat: Stat,
    pub mode: Mode,
    pub content: ContentId,
    pub size: u64,
    pub data: Data,
}

impl Snapshot {
    pub(crate) fn bytes(&self) -> io::Result<Cow<'_, [u8]>> {
        match &self.data {
            Data::Bytes(bytes) => Ok(Cow::Borrowed(bytes)),
            Data::File(file) => Ok(Cow::Owned(fs::read(file.path())?)),
        }
    }
}

#[derive(Debug)]
pub(crate) enum Taken {
    Snap(Snapshot),
    /// Nothing at the path any more (or a folder above it is gone).
    Gone,
    /// Now a folder, a socket or a device: not a file to save.
    NotFile,
    /// Kept changing for every attempt.
    Unstable,
}

fn gone(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// A symlink's exact target bytes, never followed.
pub(crate) fn link_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let target = fs::read_link(path)?;
    #[cfg(unix)]
    {
        Ok(std::os::unix::ffi::OsStrExt::as_bytes(target.as_os_str()).to_vec())
    }
    #[cfg(not(unix))]
    {
        target
            .to_str()
            .map(|text| text.as_bytes().to_vec())
            .ok_or_else(|| {
                io::Error::new(ErrorKind::InvalidData, "a symlink target that is not UTF-8")
            })
    }
}

/// The mode a regular file with this stat has. Windows has no executable bit, so a file keeps
/// the mode the Layer already knows for it.
fn file_mode(stat: &Stat, known: Option<Mode>) -> Mode {
    if cfg!(unix) {
        if stat.executable() {
            Mode::Executable
        } else {
            Mode::File
        }
    } else if known == Some(Mode::Executable) {
        Mode::Executable
    } else {
        Mode::File
    }
}

/// Takes the content of `full`. `scratch` is a folder on the same volume for clones.
pub(crate) fn take(full: &Path, scratch: &Path, known: Option<Mode>) -> io::Result<Taken> {
    for _ in 0..ATTEMPTS {
        let (kind, before) = match stat::lstat(full) {
            Ok(found) => found,
            Err(error) if gone(&error) => return Ok(Taken::Gone),
            Err(error) => return Err(error),
        };
        match kind {
            Kind::Dir | Kind::Other => return Ok(Taken::NotFile),
            Kind::Symlink => {
                let target = match link_bytes(full) {
                    Ok(target) => target,
                    Err(error) if gone(&error) => return Ok(Taken::Gone),
                    // No longer a link: look again.
                    Err(error) if error.kind() == ErrorKind::InvalidInput => continue,
                    Err(error) => return Err(error),
                };
                if matches!(stat::lstat(full), Ok((Kind::Symlink, after)) if after == before) {
                    return Ok(Taken::Snap(Snapshot {
                        stat: before,
                        mode: Mode::Symlink,
                        content: ContentId::of(&target),
                        size: target.len() as u64,
                        data: Data::Bytes(target),
                    }));
                }
            }
            Kind::File => match read_file(full, scratch, before, file_mode(&before, known)) {
                Ok(Some(snapshot)) => return Ok(Taken::Snap(snapshot)),
                Ok(None) => {}
                Err(error) if gone(&error) => return Ok(Taken::Gone),
                Err(error) => return Err(error),
            },
        }
    }
    Ok(Taken::Unstable)
}

fn unchanged(full: &Path, before: Stat) -> bool {
    matches!(stat::lstat(full), Ok((Kind::File, after)) if after == before)
}

fn read_file(
    full: &Path,
    scratch: &Path,
    before: Stat,
    mode: Mode,
) -> io::Result<Option<Snapshot>> {
    if !CLONE_UNSUPPORTED.load(Ordering::Relaxed) {
        let clone = Scratch::new(scratch)?;
        if clone_file(full, clone.path())? {
            if !unchanged(full, before) {
                return Ok(None);
            }
            // The clone is private now: nothing can change it while it is read.
            let (content, size, data) = if before.size <= IN_MEMORY {
                let bytes = fs::read(clone.path())?;
                (
                    ContentId::of(&bytes),
                    bytes.len() as u64,
                    Data::Bytes(bytes),
                )
            } else {
                let (content, size) = hash_file(clone.path(), None)?;
                (content, size, Data::File(clone))
            };
            if size != before.size {
                return Ok(None);
            }
            return Ok(Some(Snapshot {
                stat: before,
                mode,
                content,
                size,
                data,
            }));
        }
        CLONE_UNSUPPORTED.store(true, Ordering::Relaxed);
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
    let mut file = match options.open(full) {
        Ok(file) => file,
        // Swapped for a symlink between the stat and the open.
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => return Ok(None),
        Err(error) => return Err(error),
    };
    if stat::of_file(&file)? != before {
        return Ok(None);
    }
    let (content, size, data) = if before.size <= IN_MEMORY {
        let mut bytes = Vec::with_capacity(before.size as usize);
        file.read_to_end(&mut bytes)?;
        (
            ContentId::of(&bytes),
            bytes.len() as u64,
            Data::Bytes(bytes),
        )
    } else {
        let copy = Scratch::new(scratch)?;
        let mut out = File::create(copy.path())?;
        let (content, size) = hash_reader(&mut file, Some(&mut out))?;
        (content, size, Data::File(copy))
    };
    if size != before.size || !unchanged(full, before) {
        return Ok(None);
    }
    Ok(Some(Snapshot {
        stat: before,
        mode,
        content,
        size,
        data,
    }))
}

fn hash_reader(input: &mut impl Read, mut copy: Option<&mut File>) -> io::Result<(ContentId, u64)> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 1 << 20];
    let mut size = 0u64;
    loop {
        let n = match input.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        hasher.update(&buffer[..n]);
        if let Some(out) = copy.as_deref_mut() {
            out.write_all(&buffer[..n])?;
        }
        size += n as u64;
    }
    Ok((ContentId::from_bytes(hasher.finalize().into()), size))
}

/// Streams a file through SHA-256 (and optionally into `copy`).
pub(crate) fn hash_file(path: &Path, copy: Option<&mut File>) -> io::Result<(ContentId, u64)> {
    hash_reader(&mut File::open(path)?, copy)
}

/// Clones `src` to the new path `dst`. `Ok(false)` when this volume can't clone.
#[cfg(target_vendor = "apple")]
fn clone_file(src: &Path, dst: &Path) -> io::Result<bool> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    /// clonefile(2): don't follow a symlink at `src`.
    const CLONE_NOFOLLOW: u32 = 0x0001;
    let src = CString::new(src.as_os_str().as_bytes())?;
    let dst = CString::new(dst.as_os_str().as_bytes())?;
    // SAFETY: both are NUL-terminated paths that outlive the call.
    if unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), CLONE_NOFOLLOW) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENOTSUP | libc::EXDEV) => Ok(false),
        _ => Err(error),
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn clone_file(src: &Path, dst: &Path) -> io::Result<bool> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
    let source = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(src)?;
    let target = OpenOptions::new().write(true).create_new(true).open(dst)?;
    // SAFETY: both descriptors are open for the whole call; FICLONE takes the source's.
    if unsafe { libc::ioctl(target.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    drop(target);
    let _ = fs::remove_file(dst);
    match error.raw_os_error() {
        Some(libc::EOPNOTSUPP | libc::EXDEV | libc::EINVAL | libc::ENOTTY | libc::ENOSYS) => {
            Ok(false)
        }
        _ => Err(error),
    }
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
fn clone_file(_src: &Path, _dst: &Path) -> io::Result<bool> {
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(taken: Taken) -> Snapshot {
        match taken {
            Taken::Snap(snapshot) => snapshot,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn files_and_links_are_taken_with_their_stat_and_mode() {
        let dir = tempfile::tempdir().unwrap();
        let scratch = dir.path().join("scratch");
        let file = dir.path().join("f");
        fs::write(&file, b"hello").unwrap();
        let taken = snap(take(&file, &scratch, None).unwrap());
        assert_eq!(taken.content, ContentId::of(b"hello"));
        assert_eq!(taken.mode, Mode::File);
        assert_eq!(taken.stat, stat::lstat(&file).unwrap().1);
        assert_eq!(&*taken.bytes().unwrap(), b"hello");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(
                snap(take(&file, &scratch, None).unwrap()).mode,
                Mode::Executable
            );
            std::os::unix::fs::symlink("../elsewhere", dir.path().join("l")).unwrap();
            let link = snap(take(&dir.path().join("l"), &scratch, None).unwrap());
            assert_eq!(link.mode, Mode::Symlink);
            assert_eq!(&*link.bytes().unwrap(), b"../elsewhere");
        }
        assert!(matches!(
            take(&dir.path().join("none"), &scratch, None).unwrap(),
            Taken::Gone
        ));
        assert!(matches!(
            take(&dir.path().join("f/below"), &scratch, None).unwrap(),
            Taken::Gone
        ));
        assert!(matches!(
            take(dir.path(), &scratch, None).unwrap(),
            Taken::NotFile
        ));
        // Clones are removed once read.
        assert_eq!(fs::read_dir(&scratch).map_or(0, |d| d.count()), 0);
    }

    #[test]
    fn a_large_file_stays_a_private_copy_until_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let scratch = dir.path().join("scratch");
        let file = dir.path().join("big");
        let data: Vec<u8> = (0..IN_MEMORY as usize + 10)
            .map(|i| (i % 251) as u8)
            .collect();
        fs::write(&file, &data).unwrap();
        let taken = snap(take(&file, &scratch, None).unwrap());
        assert_eq!(taken.content, ContentId::of(&data));
        assert!(matches!(taken.data, Data::File(_)));
        assert_eq!(&*taken.bytes().unwrap(), data.as_slice());
        drop(taken);
        assert_eq!(fs::read_dir(&scratch).unwrap().count(), 0);
    }
}
