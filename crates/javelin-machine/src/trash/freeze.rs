use std::{fs, io, path::Path};

/// Lifts a freeze from one entry so it can be emptied or removed: the immutable flag (chflags
/// uchg on macOS, chattr +i on Linux), a macOS ACL that denies deletes, and missing owner write
/// permission. Only this one entry: the drainer lifts frozen trees folder by folder as it
/// deletes them, so no recursive unfreeze ever runs.
pub fn unfreeze(path: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    #[cfg(target_vendor = "apple")]
    macos::clear_flags_and_acl(path, &meta)?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    linux::clear_immutable(path, &meta)?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        let wanted = if meta.is_dir() {
            mode | 0o700
        } else {
            mode | 0o200
        };
        if wanted != mode {
            fs::set_permissions(path, fs::Permissions::from_mode(wanted))?;
        }
    }
    #[cfg(not(unix))]
    {
        let mut permissions = meta.permissions();
        if permissions.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            fs::set_permissions(path, permissions)?;
        }
    }
    Ok(())
}

/// Removes one file or empty folder. If a freeze refuses it, the freeze is lifted from the
/// entry and its parent folder, and the removal is tried once more. A missing entry is done.
pub fn remove_entry(path: &Path, is_dir: bool) -> io::Result<()> {
    let remove = || {
        if is_dir {
            fs::remove_dir(path)
        } else {
            fs::remove_file(path)
        }
    };
    match remove() {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) if refused(&error) => {
            if let Some(parent) = path.parent() {
                unfreeze(parent)?;
            }
            unfreeze(path)?;
            match remove() {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                other => other,
            }
        }
        Err(error) => Err(error),
    }
}

/// True for the errors a freeze causes: permission refused, or (immutable flag) not permitted.
pub fn refused(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::PermissionDenied {
        return true;
    }
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

#[cfg(target_vendor = "apple")]
mod macos {
    use super::*;
    use std::{ffi::c_void, os::darwin::fs::MetadataExt};

    const ACL_TYPE_EXTENDED: libc::c_int = 0x100;
    const FROZEN_FLAGS: u32 = libc::UF_IMMUTABLE | libc::UF_APPEND;

    unsafe extern "C" {
        fn acl_init(count: libc::c_int) -> *mut c_void;
        fn acl_set_file(
            path: *const libc::c_char,
            kind: libc::c_int,
            acl: *mut c_void,
        ) -> libc::c_int;
        fn acl_set_link_np(
            path: *const libc::c_char,
            kind: libc::c_int,
            acl: *mut c_void,
        ) -> libc::c_int;
        fn acl_free(object: *mut c_void) -> libc::c_int;
    }

    pub fn clear_flags_and_acl(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
        let c = crate::trash::rename::c_path(path)?;
        let flags = meta.st_flags();
        if flags & FROZEN_FLAGS != 0 {
            // SAFETY: a NUL-terminated path that outlives the call; lchflags never follows a link.
            if unsafe { libc::lchflags(c.as_ptr(), flags & !FROZEN_FLAGS) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        // An empty extended ACL removes every entry, including the freeze's deny rules.
        // SAFETY: acl_init returns an owned ACL or null; it is freed after use. The path is
        // NUL-terminated and outlives the calls.
        unsafe {
            let acl = acl_init(0);
            if acl.is_null() {
                return Err(io::Error::last_os_error());
            }
            let set = if meta.file_type().is_symlink() {
                acl_set_link_np(c.as_ptr(), ACL_TYPE_EXTENDED, acl)
            } else {
                acl_set_file(c.as_ptr(), ACL_TYPE_EXTENDED, acl)
            };
            let error = io::Error::last_os_error();
            acl_free(acl);
            // A filesystem without ACLs has nothing to clear.
            if set != 0 && !matches!(error.raw_os_error(), Some(libc::ENOTSUP | libc::EOPNOTSUPP)) {
                return Err(error);
            }
        }
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux {
    use super::*;
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};

    const FS_IMMUTABLE_FL: libc::c_int = 0x10;
    const FS_APPEND_FL: libc::c_int = 0x20;

    pub fn clear_immutable(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
        // A link can't carry the flag, and it can't be opened without following it.
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        let file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            // Without read permission the flag can't be read; the removal reports the rest.
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => return Ok(()),
            Err(error) => return Err(error),
        };
        let mut flags: libc::c_int = 0;
        // SAFETY: FS_IOC_GETFLAGS writes one int into `flags`; the descriptor is open.
        if unsafe { libc::ioctl(file.as_raw_fd(), libc::FS_IOC_GETFLAGS, &raw mut flags) } != 0 {
            let error = io::Error::last_os_error();
            // A filesystem without inode flags has nothing to clear.
            return match error.raw_os_error() {
                Some(libc::ENOTTY | libc::ENOTSUP | libc::EINVAL) => Ok(()),
                _ => Err(error),
            };
        }
        if flags & (FS_IMMUTABLE_FL | FS_APPEND_FL) == 0 {
            return Ok(());
        }
        flags &= !(FS_IMMUTABLE_FL | FS_APPEND_FL);
        // SAFETY: FS_IOC_SETFLAGS reads one int from `flags`; the descriptor is open.
        if unsafe { libc::ioctl(file.as_raw_fd(), libc::FS_IOC_SETFLAGS, &raw const flags) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
