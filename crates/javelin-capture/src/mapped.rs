//! The mapped-write pass (vcs.md section 7, "Memory-mapped writes"). File events don't see
//! writes through shared memory maps, and a second write to an already-dirty page doesn't
//! change a file's timestamps. So the pass lists the files inside given Layer folders that
//! some process has mapped shared and writable, and marks them "hash" in the Layer's pending
//! file: checkpoints and the Publish, Stack and Update scans then hash them instead of
//! trusting their stat.
//!
//! - Linux reads `/proc/<pid>/maps` (`rw-s` entries).
//! - macOS walks each process's file-backed regions through libproc
//!   (PROC_PIDREGIONPATHINFO2): writable now and inherited as shared, which is how mmap sets
//!   up a MAP_SHARED region (a MAP_PRIVATE one is copy-on-write and never reaches the file).
//! - Elsewhere the pass is unsupported, and says so.
//!
//! Processes the caller may not inspect (other users') are counted, not read. A pass costs
//! CPU in proportion to the number of mapped regions on the machine, so the sender spaces
//! passes out with [PassInterval].

use std::{
    io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::pending::{self, Record};

/// One file some process has mapped for writing.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct MappedFile {
    /// Index into the folders the pass was given.
    pub folder: usize,
    pub path: PathBuf,
    pub pid: u32,
}

/// Processes and regions one pass looked at.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Counts {
    pub processes: usize,
    /// Processes whose mappings could not be read (another user's, or gone mid-pass).
    pub unreadable: usize,
    /// Mapped regions looked at.
    pub regions: usize,
}

/// What one pass found and what it cost.
#[derive(Clone, Debug)]
pub struct Pass {
    pub files: Vec<MappedFile>,
    pub counts: Counts,
    /// CPU time the pass took on its thread (wall time where that can't be read).
    pub cpu: Duration,
    pub wall: Duration,
    /// When the pass started: a mapping made before this is in it.
    pub started: SystemTime,
}

fn thread_cpu() -> Option<Duration> {
    #[cfg(unix)]
    {
        let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
        // SAFETY: `ts` is a writable timespec.
        if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) } == 0 {
            return Some(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32));
        }
        None
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Lists files under `folders` that a process has mapped shared and writable.
pub fn pass(folders: &[PathBuf]) -> io::Result<Pass> {
    let started = SystemTime::now();
    let wall = std::time::Instant::now();
    let cpu = thread_cpu();
    // Mappings name files with symlinks resolved.
    let canonical: Vec<PathBuf> = folders
        .iter()
        .map(|f| std::fs::canonicalize(f).unwrap_or_else(|_| f.clone()))
        .collect();
    let mut files: Vec<MappedFile> = Vec::new();
    let mut counts = Counts::default();
    os::scan(
        &mut |pid, path: &Path| {
            if let Some(folder) = canonical.iter().position(|f| path.starts_with(f)) {
                let rest = path.strip_prefix(&canonical[folder]).unwrap_or(path);
                let mapped = MappedFile {
                    folder,
                    path: folders[folder].join(rest),
                    pid,
                };
                if !files.contains(&mapped) {
                    files.push(mapped);
                }
            }
        },
        &mut counts,
    )?;
    let wall = wall.elapsed();
    files.sort();
    Ok(Pass {
        files,
        counts,
        cpu: match (cpu, thread_cpu()) {
            (Some(before), Some(after)) => after.saturating_sub(before),
            _ => wall,
        },
        wall,
        started,
    })
}

/// One Layer's share of a pass: its folder, its pending file and its pass timestamp file.
#[derive(Clone, Debug)]
pub struct PassTarget {
    pub folder: PathBuf,
    pub pending: PathBuf,
    pub stamp: PathBuf,
}

/// Runs a pass over `targets`, appends a "hash" record for each mapped file to its Layer's
/// pending file, then writes each Layer's pass timestamp (the pass's start).
pub fn run(targets: &[PassTarget]) -> io::Result<Pass> {
    let folders: Vec<PathBuf> = targets.iter().map(|t| t.folder.clone()).collect();
    let found = pass(&folders)?;
    for (index, target) in targets.iter().enumerate() {
        let records: Vec<Record> = found
            .files
            .iter()
            .filter(|f| f.folder == index)
            .map(|f| Record::Hash(f.path.clone()))
            .collect();
        pending::append(&target.pending, &records)?;
        let nanos = found
            .started
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        javelin_os::write_atomic(&target.stamp, nanos.to_string().as_bytes(), false)?;
    }
    Ok(found)
}

/// When a Layer's last pass started, if it had one.
pub fn last_pass(stamp: &Path) -> io::Result<Option<SystemTime>> {
    match std::fs::read_to_string(stamp) {
        Ok(text) => {
            let nanos: u128 = text.trim().parse().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: not a timestamp", stamp.display()),
                )
            })?;
            let nanos = u64::try_from(nanos).unwrap_or(u64::MAX);
            Ok(Some(UNIX_EPOCH + Duration::from_nanos(nanos)))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// True when a checkpoint must run its own pass first: no pass yet, or the last one is older
/// than the interval.
pub fn due(stamp: &Path, interval: Duration, now: SystemTime) -> io::Result<bool> {
    Ok(match last_pass(stamp)? {
        None => true,
        Some(at) => now.duration_since(at).unwrap_or(Duration::ZERO) >= interval,
    })
}

/// How often the sender runs a pass: a few seconds at first, stretched so passes stay under a
/// fixed share of one core.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PassInterval {
    pub floor: Duration,
    /// The share of one core passes may use, such as 0.01 for 1%.
    pub share: f64,
}

impl Default for PassInterval {
    fn default() -> Self {
        Self {
            floor: Duration::from_secs(3),
            share: 0.01,
        }
    }
}

impl PassInterval {
    /// The interval after a pass that cost `cpu`: long enough that `cpu` per interval is
    /// within the share, and never under the floor.
    pub fn after(&self, cpu: Duration) -> Duration {
        let stretched = if self.share > 0.0 {
            Duration::try_from_secs_f64(cpu.as_secs_f64() / self.share).unwrap_or(Duration::MAX)
        } else {
            Duration::MAX
        };
        stretched.max(self.floor)
    }
}

#[cfg(target_os = "linux")]
mod os {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    /// The kernel writes a newline in a mapped path as `\012` (seq_file escaping).
    fn unescape(path: &[u8]) -> PathBuf {
        let mut out = Vec::with_capacity(path.len());
        let mut i = 0;
        while i < path.len() {
            if path[i..].starts_with(b"\\012") {
                out.push(b'\n');
                i += 4;
            } else {
                out.push(path[i]);
                i += 1;
            }
        }
        PathBuf::from(std::ffi::OsString::from_vec(out))
    }

    pub fn scan(found: &mut dyn FnMut(u32, &Path), pass: &mut Counts) -> io::Result<()> {
        for entry in std::fs::read_dir("/proc")? {
            let Ok(entry) = entry else { continue };
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            pass.processes += 1;
            let Ok(maps) = std::fs::read(entry.path().join("maps")) else {
                pass.unreadable += 1;
                continue;
            };
            for line in maps.split(|&b| b == b'\n') {
                pass.regions += usize::from(!line.is_empty());
                // start-end perms offset dev inode path
                let mut fields = line.splitn(6, |&b| b == b' ');
                let (_, Some(perms)) = (fields.next(), fields.next()) else {
                    continue;
                };
                if perms.len() < 4 || perms[1] != b'w' || perms[3] != b's' {
                    continue;
                }
                let Some(rest) = fields.nth(3) else { continue };
                let path = rest.trim_ascii_start();
                if path.first() != Some(&b'/') || path.ends_with(b" (deleted)") {
                    continue;
                }
                found(pid, &unescape(path));
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod os {
    use super::*;
    use std::{ffi::CStr, os::unix::ffi::OsStrExt};

    const PROC_PIDREGIONPATHINFO2: libc::c_int = 22;
    const VM_PROT_WRITE: u32 = 0x02;
    const VM_INHERIT_SHARE: u32 = 0;

    /// struct proc_regioninfo (sys/proc_info.h).
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct RegionInfo {
        protection: u32,
        max_protection: u32,
        inheritance: u32,
        flags: u32,
        offset: u64,
        behavior: u32,
        user_wired_count: u32,
        user_tag: u32,
        pages_resident: u32,
        pages_shared_now_private: u32,
        pages_swapped_out: u32,
        pages_dirtied: u32,
        ref_count: u32,
        shadow_depth: u32,
        share_mode: u32,
        private_pages_resident: u32,
        shared_pages_resident: u32,
        obj_id: u32,
        depth: u32,
        address: u64,
        size: u64,
    }

    /// struct proc_regionwithpathinfo.
    #[repr(C)]
    struct RegionWithPath {
        region: RegionInfo,
        vnode: libc::vnode_info_path,
    }

    fn pids() -> io::Result<Vec<libc::pid_t>> {
        // SAFETY: a null buffer asks for the count.
        let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut pids = vec![0 as libc::pid_t; count as usize + 64];
        let bytes = (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
        // SAFETY: `pids` has room for `bytes` bytes.
        let filled = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        if filled < 0 {
            return Err(io::Error::last_os_error());
        }
        pids.truncate(filled as usize);
        Ok(pids)
    }

    pub fn scan(found: &mut dyn FnMut(u32, &Path), pass: &mut Counts) -> io::Result<()> {
        let size = std::mem::size_of::<RegionWithPath>() as libc::c_int;
        // SAFETY: an all-zero RegionWithPath is a valid value of plain C data.
        let mut info: RegionWithPath = unsafe { std::mem::zeroed() };
        for pid in pids()? {
            if pid <= 0 {
                continue;
            }
            pass.processes += 1;
            let mut address = 0u64;
            let mut first = true;
            loop {
                // SAFETY: `info` is a writable buffer of exactly `size` bytes.
                let read = unsafe {
                    libc::proc_pidinfo(
                        pid,
                        PROC_PIDREGIONPATHINFO2,
                        address,
                        (&raw mut info).cast(),
                        size,
                    )
                };
                if read != size {
                    if first {
                        // EPERM (another user's process) or ESRCH (it exited), or no
                        // file-backed regions at all; only the first two are unreadable.
                        let error = io::Error::last_os_error();
                        if read < 0
                            || matches!(error.raw_os_error(), Some(libc::EPERM | libc::ESRCH))
                        {
                            pass.unreadable += 1;
                        }
                    }
                    break;
                }
                first = false;
                pass.regions += 1;
                let region = info.region;
                if region.protection & VM_PROT_WRITE != 0 && region.inheritance == VM_INHERIT_SHARE
                {
                    // SAFETY: the kernel NUL-terminates vip_path within its MAXPATHLEN bytes.
                    let path = unsafe { CStr::from_ptr(info.vnode.vip_path.as_ptr().cast()) };
                    found(
                        pid as u32,
                        Path::new(std::ffi::OsStr::from_bytes(path.to_bytes())),
                    );
                }
                let next = region.address.saturating_add(region.size.max(1));
                if next <= address {
                    break;
                }
                address = next;
            }
        }
        Ok(())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod os {
    use super::*;

    pub fn scan(_found: &mut dyn FnMut(u32, &Path), _pass: &mut Counts) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the mapped-write pass runs on Linux and macOS only",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_interval_starts_at_its_floor_and_stretches_to_keep_its_share() {
        let rule = PassInterval {
            floor: Duration::from_secs(3),
            share: 0.01,
        };
        assert_eq!(rule.after(Duration::from_millis(7)), Duration::from_secs(3));
        assert_eq!(
            rule.after(Duration::from_millis(50)),
            Duration::from_secs(5)
        );
        assert_eq!(rule.after(Duration::from_secs(1)), Duration::from_secs(100));
        let never = PassInterval { share: 0.0, ..rule };
        assert_eq!(never.after(Duration::from_millis(1)), Duration::MAX);
    }

    #[test]
    fn a_pass_is_due_without_a_stamp_or_once_its_stamp_is_older_than_the_interval() {
        let dir = tempfile::tempdir().unwrap();
        let stamp = dir.path().join("mapped-pass");
        let now = SystemTime::now();
        assert!(due(&stamp, Duration::from_secs(3), now).unwrap());
        let nanos = (now - Duration::from_secs(10))
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::fs::write(&stamp, nanos.to_string()).unwrap();
        assert!(due(&stamp, Duration::from_secs(3), now).unwrap());
        assert!(!due(&stamp, Duration::from_secs(60), now).unwrap());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    mod mappings {
        use super::*;
        use std::os::fd::AsRawFd;

        struct Map(*mut libc::c_void, usize);

        impl Map {
            fn new(path: &Path, prot: libc::c_int, flags: libc::c_int) -> Self {
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(path)
                    .unwrap();
                let len = 4096;
                // SAFETY: maps an open file of at least `len` bytes; unmapped in Drop.
                let addr = unsafe {
                    libc::mmap(std::ptr::null_mut(), len, prot, flags, file.as_raw_fd(), 0)
                };
                assert_ne!(addr, libc::MAP_FAILED);
                Self(addr, len)
            }
        }

        impl Drop for Map {
            fn drop(&mut self) {
                // SAFETY: unmaps exactly what new mapped.
                unsafe { libc::munmap(self.0, self.1) };
            }
        }

        #[test]
        fn only_shared_writable_mappings_inside_the_folders_are_found() {
            let dir = tempfile::tempdir().unwrap();
            let layer = dir.path().join("layer");
            let outside = dir.path().join("outside");
            std::fs::create_dir_all(&layer).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            for path in [
                layer.join("db"),
                layer.join("private"),
                layer.join("readonly"),
                outside.join("db"),
            ] {
                std::fs::write(&path, vec![0u8; 4096]).unwrap();
            }
            let rw = libc::PROT_READ | libc::PROT_WRITE;
            let shared = Map::new(&layer.join("db"), rw, libc::MAP_SHARED);
            let _private = Map::new(&layer.join("private"), rw, libc::MAP_PRIVATE);
            let _readonly = Map::new(&layer.join("readonly"), libc::PROT_READ, libc::MAP_SHARED);
            let _outside = Map::new(&outside.join("db"), rw, libc::MAP_SHARED);

            let targets = [PassTarget {
                folder: layer.clone(),
                pending: dir.path().join("pending"),
                stamp: dir.path().join("stamp"),
            }];
            let found = run(&targets).unwrap();
            let paths: Vec<_> = found.files.iter().map(|f| f.path.clone()).collect();
            assert_eq!(paths, [layer.join("db")]);
            assert_eq!(found.files[0].pid, std::process::id());
            assert!(found.counts.processes >= 1 && found.counts.regions >= 1);
            assert_eq!(
                pending::read(&targets[0].pending).unwrap(),
                [Record::Hash(layer.join("db"))]
            );
            assert!(
                !due(
                    &targets[0].stamp,
                    Duration::from_secs(60),
                    SystemTime::now()
                )
                .unwrap()
            );

            drop(shared);
            assert!(pass(&[layer]).unwrap().files.is_empty());
        }
    }
}
