//! The few machine facts the budget and the limits are derived from.

use std::{io, path::Path};

/// Logical cores, at least 1.
pub fn cores() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1)
}

/// Physical memory in bytes.
pub fn ram_bytes() -> io::Result<u64> {
    #[cfg(target_vendor = "apple")]
    {
        let mut bytes: u64 = 0;
        let mut size = std::mem::size_of::<u64>();
        // SAFETY: the name is NUL-terminated and `bytes` is a writable buffer of `size` bytes.
        let status = unsafe {
            libc::sysctlbyname(
                c"hw.memsize".as_ptr(),
                (&raw mut bytes).cast(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if status != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(bytes)
    }
    #[cfg(target_os = "linux")]
    {
        let info = std::fs::read_to_string("/proc/meminfo")?;
        info.lines()
            .find_map(|line| line.strip_prefix("MemTotal:"))
            .and_then(|rest| {
                rest.trim()
                    .trim_end_matches("kB")
                    .trim()
                    .parse::<u64>()
                    .ok()
            })
            .map(|kib| kib * 1024)
            .ok_or_else(|| io::Error::other("no MemTotal in /proc/meminfo"))
    }
    #[cfg(windows)]
    {
        windows::ram_bytes()
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "linux", windows)))]
    {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Space on the volume holding `path`: (total, available to this user), in bytes.
pub fn disk_space(path: &Path) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let c_path = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: zeroed statvfs is a valid out-buffer; the path is NUL-terminated.
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: as above; `stat` lives across the call.
        if unsafe { libc::statvfs(c_path.as_ptr(), &raw mut stat) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let unit = stat.f_frsize as u64;
        Ok((stat.f_blocks as u64 * unit, stat.f_bavail as u64 * unit))
    }
    #[cfg(windows)]
    {
        windows::disk_space(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// The device a path lives on, the number a mount changes. Windows: 0 (no stable number is
/// read there; the marker file alone guards the mount).
pub fn device_of(path: &Path) -> io::Result<u64> {
    let meta = std::fs::symlink_metadata(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(meta.dev())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        Ok(0)
    }
}

/// The filesystem's name for reports: "apfs", "xfs", "ext4", "tmpfs" and so on.
pub fn filesystem_name(path: &Path) -> io::Result<String> {
    #[cfg(target_vendor = "apple")]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let c_path = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: zeroed statfs is a valid out-buffer; the path is NUL-terminated.
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: as above; `stat` lives across the call.
        if unsafe { libc::statfs(c_path.as_ptr(), &raw mut stat) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let name: Vec<u8> = stat
            .f_fstypename
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        Ok(String::from_utf8_lossy(&name).into_owned())
    }
    #[cfg(target_os = "linux")]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let c_path = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: zeroed statfs is a valid out-buffer; the path is NUL-terminated.
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: as above; `stat` lives across the call.
        if unsafe { libc::statfs(c_path.as_ptr(), &raw mut stat) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(linux_fs_name(stat.f_type as i64))
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
    {
        let _ = path;
        Ok("unknown".into())
    }
}

/// Names of the Linux filesystems the support matrix mentions, by statfs magic.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn linux_fs_name(magic: i64) -> String {
    match magic {
        0x5846_5342 => "xfs".into(),
        0x9123_683e => "btrfs".into(),
        0xef53 => "ext4".into(),
        0x0102_1994 => "tmpfs".into(),
        0x794c_7630 => "overlayfs".into(),
        0x6969 => "nfs".into(),
        0xff53_4d42 | 0xfe53_4d42 => "smb".into(),
        0x6573_5546 => "fuse".into(),
        0x2fc1_2fc1 => "zfs".into(),
        0xcafe_4a11 => "bcachefs".into(),
        other => format!("unknown ({other:#x})"),
    }
}

/// Whether the machine has CPU to spare: the one-minute load average is below the core
/// count. `None` where no load average is read (Windows), which the limits treat as busy.
pub fn cpu_free() -> Option<bool> {
    #[cfg(unix)]
    {
        let mut load = [0f64; 3];
        // SAFETY: `load` holds 3 doubles, the count passed.
        if unsafe { libc::getloadavg(load.as_mut_ptr(), 3) } < 1 {
            return None;
        }
        Some(load[0] < f64::from(cores()))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(windows)]
mod windows {
    use std::{io, os::windows::ffi::OsStrExt, path::Path};

    #[repr(C)]
    struct MemoryStatusEx {
        length: u32,
        memory_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }

    unsafe extern "system" {
        fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
        fn GetDiskFreeSpaceExW(
            directory: *const u16,
            free_to_caller: *mut u64,
            total: *mut u64,
            free_total: *mut u64,
        ) -> i32;
    }

    pub(super) fn ram_bytes() -> io::Result<u64> {
        // SAFETY: a zeroed MemoryStatusEx with its length set is the documented input.
        let mut status: MemoryStatusEx = unsafe { std::mem::zeroed() };
        status.length = std::mem::size_of::<MemoryStatusEx>() as u32;
        // SAFETY: `status` is a writable struct of the size it declares.
        if unsafe { GlobalMemoryStatusEx(&raw mut status) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(status.total_phys)
    }

    pub(super) fn disk_space(path: &Path) -> io::Result<(u64, u64)> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let (mut free, mut total, mut all_free) = (0u64, 0u64, 0u64);
        // SAFETY: `wide` is NUL-terminated; the three outputs are writable u64s.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &raw mut free,
                &raw mut total,
                &raw mut all_free,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((total, free))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machine_facts_are_readable_here() {
        assert!(cores() >= 1);
        assert!(ram_bytes().unwrap() >= 256 << 20);
        let dir = tempfile::tempdir().unwrap();
        let (total, free) = disk_space(dir.path()).unwrap();
        assert!(total > 0 && free <= total);
        device_of(dir.path()).unwrap();
        assert!(!filesystem_name(dir.path()).unwrap().is_empty());
        assert_eq!(linux_fs_name(0x5846_5342), "xfs");
        assert_eq!(linux_fs_name(0xef53), "ext4");
    }
}
