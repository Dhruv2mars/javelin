use std::io;

/// One process, named so that a reused process ID can't be mistaken for it: the ID plus a
/// number the operating system gives only to that process. Records that say "this process
/// holds X" store both.
///
/// The pair names a process within one boot. A record that can outlive a restart stores the
/// [`boot_id`] beside it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct ProcessRef {
    pub pid: u32,
    /// The kernel's unique process number on macOS (never reused within a boot, readable for
    /// every user's processes); the start time in clock ticks since boot on Linux. Only ever
    /// compared for equality, on one machine, within one boot.
    pub start: u64,
}

impl ProcessRef {
    /// This process.
    pub fn current() -> io::Result<Self> {
        let pid = std::process::id();
        Self::of(pid)?.ok_or_else(|| io::Error::other("this process has no start time"))
    }

    /// The live process with this ID, if there is one.
    pub fn of(pid: u32) -> io::Result<Option<Self>> {
        Ok(start_time(pid)?.map(|start| Self { pid, start }))
    }

    /// True while this exact process exists. A process that exited, or whose ID now belongs
    /// to a different process, is not alive. A zombie counts as alive until it is reaped.
    ///
    /// When the lookup itself fails (always on Windows today, where nothing is read), this
    /// answers `true`: a holder is never declared dead without proof. A caller that must tell
    /// "alive" from "unknown" uses [`ProcessRef::of`], which returns the error.
    pub fn is_alive(&self) -> bool {
        match start_time(self.pid) {
            Ok(Some(start)) => start == self.start,
            Ok(None) => false,
            Err(_) => true,
        }
    }
}

/// XNU's `struct proc_uniqidentifierinfo` (bsd/sys/proc_info.h); the libc crate has neither
/// it nor its flavor number.
#[cfg(target_vendor = "apple")]
#[repr(C)]
struct UniqueIdInfo {
    uuid: [u8; 16],
    unique_id: u64,
    parent_unique_id: u64,
    id_version: i32,
    parent_id_version: i32,
    reserved: [u64; 2],
}

#[cfg(target_vendor = "apple")]
const PROC_PIDUNIQIDENTIFIERINFO: libc::c_int = 17;

/// The unique-ID lookup, not `PROC_PIDTBSDINFO`'s start time: the kernel refuses the latter
/// with EPERM for another user's process, which would leave a recycled ID looking alive.
#[cfg(target_vendor = "apple")]
fn start_time(pid: u32) -> io::Result<Option<u64>> {
    let mut info: UniqueIdInfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<UniqueIdInfo>() as libc::c_int;
    // SAFETY: `info` is a writable buffer of exactly `size` bytes.
    let read = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            PROC_PIDUNIQIDENTIFIERINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if read == size {
        return Ok(Some(info.unique_id));
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(None),
        _ => Err(error),
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn start_time(pid: u32) -> io::Result<Option<u64>> {
    let stat = match std::fs::read(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        // The process exited between open and read.
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => return Ok(None),
        Err(error) => return Err(error),
    };
    stat_start_time(&stat)
        .map(Some)
        .ok_or_else(|| io::Error::other(format!("unreadable /proc/{pid}/stat")))
}

/// The start time in a `/proc/<pid>/stat` line. The command name (field 2) is in parentheses
/// and holds any bytes the process chose (spaces, parentheses, bytes that are not UTF-8), so
/// the line is read as bytes and fields are counted from the last ')'. starttime is field 22.
#[cfg(any(target_os = "linux", target_os = "android", all(test, unix)))]
fn stat_start_time(stat: &[u8]) -> Option<u64> {
    let end = stat.iter().rposition(|&byte| byte == b')')?;
    let field = stat[end + 1..]
        .split(u8::is_ascii_whitespace)
        .filter(|field| !field.is_empty())
        .nth(19)?;
    std::str::from_utf8(field).ok()?.parse().ok()
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
fn start_time(pid: u32) -> io::Result<Option<u64>> {
    if pid == std::process::id() {
        return Ok(Some(0));
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "process start times are not read on this platform",
    ))
}

/// An ID that changes on every boot and never within one. A record written under one boot ID
/// and read under another was written before a restart.
pub fn boot_id() -> io::Result<String> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        Ok(std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?
            .trim()
            .to_owned())
    }
    #[cfg(target_vendor = "apple")]
    {
        // The boot session UUID, not kern.boottime: the kernel moves the boot time whenever
        // the wall clock is set, which would read as a restart.
        let mut uuid = [0u8; 64];
        let mut size = uuid.len();
        // SAFETY: the name is NUL-terminated and `uuid` is a writable buffer of `size` bytes.
        let status = unsafe {
            libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                uuid.as_mut_ptr().cast(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if status != 0 {
            return Err(io::Error::last_os_error());
        }
        let text = std::ffi::CStr::from_bytes_until_nul(&uuid[..size])
            .ok()
            .and_then(|text| text.to_str().ok())
            .filter(|text| !text.is_empty())
            .ok_or_else(|| io::Error::other("unreadable kern.bootsessionuuid"))?;
        Ok(text.to_owned())
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the boot ID is not read on this platform",
        ))
    }
}

/// When this boot began, on the wall clock as it reads now: the wall clock minus the time since
/// boot, sleep included. Unclean-start recovery tells a file modified after the restart from one
/// modified before it with this. Read again rather than stored, since setting the wall clock
/// moves it.
pub fn booted_at() -> io::Result<std::time::SystemTime> {
    #[cfg(unix)]
    {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let clock = libc::CLOCK_BOOTTIME;
        // Apple's CLOCK_MONOTONIC keeps counting while the machine sleeps.
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let clock = libc::CLOCK_MONOTONIC;
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `now` is a valid, writable timespec for the call.
        if unsafe { libc::clock_gettime(clock, &raw mut now) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let up = std::time::Duration::new(now.tv_sec as u64, now.tv_nsec as u32);
        std::time::SystemTime::now()
            .checked_sub(up)
            .ok_or_else(|| io::Error::other("the time since boot is past the wall clock"))
    }
    #[cfg(not(unix))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the boot time is not read on this platform",
        ))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn this_boot_began_in_the_past_and_after_this_process_did_not() {
        let booted = booted_at().unwrap();
        let now = std::time::SystemTime::now();
        assert!(booted < now);
        // Two readings agree to well within a second.
        let again = booted_at().unwrap();
        let apart = again
            .duration_since(booted)
            .or_else(|e| Ok::<_, ()>(e.duration()))
            .unwrap();
        assert!(apart < std::time::Duration::from_secs(1), "{apart:?}");
    }

    #[test]
    fn this_process_is_alive_and_keeps_one_start_time() {
        let me = ProcessRef::current().unwrap();
        assert_eq!(me.pid, std::process::id());
        assert_eq!(ProcessRef::current().unwrap(), me);
        assert!(me.is_alive());
    }

    #[test]
    fn an_exited_child_and_a_reused_id_are_not_alive() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let child_ref = ProcessRef::of(child.id()).unwrap().unwrap();
        assert!(child_ref.is_alive());
        // The same ID with another start time is a different process.
        let reused = ProcessRef {
            pid: child_ref.pid,
            start: child_ref.start + 1,
        };
        assert!(!reused.is_alive());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!child_ref.is_alive());
        assert_eq!(ProcessRef::of(child_ref.pid).unwrap(), None);
    }

    #[test]
    fn a_process_of_another_user_is_identified_not_assumed_alive() {
        // Process 1 belongs to root. Its identity must be readable, so that a record naming
        // an ID that now belongs to it is seen as a different process.
        let init = ProcessRef::of(1).unwrap().unwrap();
        assert!(init.is_alive());
        let recycled = ProcessRef {
            pid: 1,
            start: init.start + 1,
        };
        assert!(!recycled.is_alive());
    }

    #[test]
    fn a_stat_line_is_read_whatever_bytes_the_command_name_holds() {
        let tail = b" S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 4242 20 21";
        for name in [&b"sh"[..], b"a b) (c", b"caf\xe9 \xff\xfe)"] {
            let stat = [b"77 (", name, b")", tail].concat();
            assert_eq!(stat_start_time(&stat), Some(4242), "{name:?}");
        }
        assert_eq!(stat_start_time(b"77 (sh) S 1 2"), None);
        assert_eq!(stat_start_time(b"no parenthesis"), None);
    }

    #[test]
    fn the_boot_id_is_stable_within_a_boot() {
        let id = boot_id().unwrap();
        assert!(!id.is_empty());
        assert_eq!(boot_id().unwrap(), id);
    }
}
