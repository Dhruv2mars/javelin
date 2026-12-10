use std::io;

/// One process, named so that a reused process ID can't be mistaken for it: the ID plus the
/// time the process started. Records that say "this process holds X" store both.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct ProcessRef {
    pub pid: u32,
    /// The start time in the operating system's own unit (microseconds since the epoch on
    /// macOS, clock ticks since boot on Linux). Only ever compared for equality, on one
    /// machine, within one boot.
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
    /// On a platform where start times can't be read (Windows today), this answers `true`:
    /// a holder is never declared dead without proof.
    pub fn is_alive(&self) -> bool {
        match start_time(self.pid) {
            Ok(Some(start)) => start == self.start,
            Ok(None) => false,
            Err(_) => true,
        }
    }
}

#[cfg(target_vendor = "apple")]
fn start_time(pid: u32) -> io::Result<Option<u64>> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` is a writable buffer of exactly `size` bytes.
    let read = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if read == size {
        return Ok(Some(
            info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        ));
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        // No such process. A process of another user answers EPERM, so it exists; its start
        // time is unreadable, which callers treat as "alive".
        Some(libc::ESRCH) => Ok(None),
        _ => Err(error),
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn start_time(pid: u32) -> io::Result<Option<u64>> {
    let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        // The process exited between open and read.
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => return Ok(None),
        Err(error) => return Err(error),
    };
    // The command name (field 2) is in parentheses and may itself hold spaces and
    // parentheses, so fields are counted from the last ')'. starttime is field 22.
    stat.rfind(')')
        .and_then(|end| stat[end + 1..].split_ascii_whitespace().nth(19))
        .and_then(|field| field.parse().ok())
        .map(Some)
        .ok_or_else(|| io::Error::other(format!("unreadable /proc/{pid}/stat")))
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
        let mut boot: libc::timeval = unsafe { std::mem::zeroed() };
        let mut size = std::mem::size_of::<libc::timeval>();
        // SAFETY: the name is NUL-terminated and `boot` is a writable buffer of `size` bytes.
        let status = unsafe {
            libc::sysctlbyname(
                c"kern.boottime".as_ptr(),
                (&raw mut boot).cast(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if status != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(format!("{}.{:06}", boot.tv_sec, boot.tv_usec))
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the boot ID is not read on this platform",
        ))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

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
    fn the_boot_id_is_stable_within_a_boot() {
        let id = boot_id().unwrap();
        assert!(!id.is_empty());
        assert_eq!(boot_id().unwrap(), id);
    }
}
