use std::{io, path::Path};

/// Renames `from` to `to`, failing with `AlreadyExists` rather than replacing `to`. The check
/// and the rename are one system call, so nothing can appear at `to` in between, and a file a
/// tool just wrote is never overwritten.
pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    imp::rename_new(from, to)
}

/// Swaps two existing paths in one step: afterwards each name holds what the other held.
/// Neither name is ever missing, so a tool that opens either one sees one of the two entries,
/// never nothing (renamex_np RENAME_SWAP on macOS, renameat2 RENAME_EXCHANGE on Linux).
/// Windows has no such call and answers `Unsupported`.
pub fn exchange(a: &Path, b: &Path) -> io::Result<()> {
    imp::exchange(a, b)
}

#[cfg(unix)]
pub(crate) fn c_path(path: &Path) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path holds a NUL byte"))
}

#[cfg(target_vendor = "apple")]
mod imp {
    use super::*;

    fn renamex(from: &Path, to: &Path, flags: libc::c_uint) -> io::Result<()> {
        let (from, to) = (c_path(from)?, c_path(to)?);
        // SAFETY: both arguments are NUL-terminated paths that outlive the call.
        if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), flags) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
        renamex(from, to, libc::RENAME_EXCL)
    }

    pub fn exchange(a: &Path, b: &Path) -> io::Result<()> {
        renamex(a, b, libc::RENAME_SWAP)
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod imp {
    use super::*;

    const RENAME_NOREPLACE: libc::c_uint = 1;
    const RENAME_EXCHANGE: libc::c_uint = 2;

    fn renameat2(from: &Path, to: &Path, flags: libc::c_uint) -> io::Result<()> {
        let (from, to) = (c_path(from)?, c_path(to)?);
        // SAFETY: both arguments are NUL-terminated paths that outlive the call; AT_FDCWD
        // makes them relative to the working directory like rename(2).
        let renamed = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                flags,
            )
        };
        if renamed == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
        renameat2(from, to, RENAME_NOREPLACE)
    }

    pub fn exchange(a: &Path, b: &Path) -> io::Result<()> {
        renameat2(a, b, RENAME_EXCHANGE)
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::os::windows::ffi::OsStrExt;

    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
        let (from, to) = (wide(from), wide(to));
        // SAFETY: both arguments are NUL-terminated UTF-16 paths that outlive the call. With
        // no MOVEFILE_REPLACE_EXISTING flag the move fails if `to` exists.
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub fn exchange(_a: &Path, _b: &Path) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Windows has no atomic exchange of two paths",
        ))
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use super::*;

    pub fn rename_new(_from: &Path, _to: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn exchange(_a: &Path, _b: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn rename_new_never_replaces_and_exchange_swaps_files_and_folders() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        fs::write(&a, "one").unwrap();
        fs::write(&b, "two").unwrap();
        let error = rename_new(&a, &b).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&b).unwrap(), "two");
        exchange(&a, &b).unwrap();
        assert_eq!(fs::read_to_string(&a).unwrap(), "two");
        assert_eq!(fs::read_to_string(&b).unwrap(), "one");

        let (x, y) = (dir.path().join("x"), dir.path().join("y"));
        fs::create_dir(&x).unwrap();
        fs::write(x.join("in-x"), "").unwrap();
        fs::create_dir(&y).unwrap();
        exchange(&x, &y).unwrap();
        assert!(y.join("in-x").exists());
        assert!(!x.join("in-x").exists());
        rename_new(&y, &dir.path().join("z")).unwrap();
        assert!(dir.path().join("z/in-x").exists());
    }
}
