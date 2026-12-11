//! The Linux fanotify watcher's kernel side (vcs.md section 7, "Linux watcher"): the mark,
//! the reader thread, and turning folder handles into paths. What events mean is decided in
//! [crate::watcher]; the event-buffer parser here is portable so it is tested everywhere.
//!
//! # The mark and the setup helper
//!
//! The watcher needs a notify-only fanotify group with a filesystem mark on the Javelin volume
//! only, reporting folder handle and name (FAN_REPORT_DFID_NAME, Linux 5.9) with rename
//! events (FAN_RENAME, Linux 5.17), and a bounded queue. Creating one needs CAP_SYS_ADMIN, so
//! the sender never creates it: `javelin setup` installs a tiny helper, executable only by the
//! Javelin group, and the sender takes the mark from it. The helper's interface:
//!
//! - It takes no arguments and reads one root-owned config naming the volume's mount point and
//!   device ID; it refuses if the mounted device differs.
//! - It calls exactly what [open_mark] does: `fanotify_init(FAN_CLASS_NOTIF | FAN_CLOEXEC |
//!   FAN_NONBLOCK | FAN_REPORT_DFID_NAME, O_RDONLY | O_LARGEFILE)` (no FAN_UNLIMITED_QUEUE: the
//!   queue is the one sized at setup through `/proc/sys/fs/fanotify/max_queued_events`), then
//!   `fanotify_mark(fd, FAN_MARK_ADD | FAN_MARK_FILESYSTEM, MASK, AT_FDCWD, mount point)`
//!   with MASK = [mask::WATCHED].
//! - It hands the descriptor to the sender over a Unix socket pair (SCM_RIGHTS), then stays
//!   as the sender's child with one right: on request, turn a folder handle on that one
//!   filesystem into a path (`open_by_handle_at`, which needs CAP_DAC_READ_SEARCH, then
//!   `readlink` of `/proc/self/fd/N`), answering the path, "stale" (ESTALE or a deleted
//!   folder) or an error. That is the [HandleResolver] the sender passes to [Watcher::start].
//!   It refuses handles whose fsid is not the volume's, and exits when the socket closes.
//!
//! In tests and on the Linux VM, running as root, [open_mark] and [OpenByHandle] stand in for
//! the helper.
//!
//! [HandleResolver]: crate::watcher::HandleResolver
//! [mask::WATCHED]: crate::watcher::mask::WATCHED

use std::ffi::OsString;

use crate::watcher::{FileHandle, WatchEvent, mask};

const METADATA_LEN: usize = 24;
const METADATA_VERSION: u8 = 3;
const INFO_FID: u8 = 1;
const INFO_DFID_NAME: u8 = 2;
const INFO_DFID: u8 = 3;
const INFO_OLD_DFID_NAME: u8 = 10;
const INFO_NEW_DFID_NAME: u8 = 12;

/// A buffer that is not what the kernel writes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParseError(pub String);

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_ne_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

#[cfg(unix)]
fn os_string(bytes: &[u8]) -> OsString {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::OsStr::from_bytes(bytes).to_os_string()
}

#[cfg(not(unix))]
fn os_string(bytes: &[u8]) -> OsString {
    String::from_utf8_lossy(bytes).into_owned().into()
}

/// One fid info record: the folder's handle, and the name for the *_NAME kinds.
fn fid_record(record: &[u8]) -> Option<(FileHandle, Option<OsString>)> {
    let fsid: [u8; 8] = record.get(4..12)?.try_into().ok()?;
    let handle_bytes = u32_at(record, 12)? as usize;
    let handle_type = i32::from_ne_bytes(record.get(16..20)?.try_into().ok()?);
    let handle_end = 20usize.checked_add(handle_bytes)?;
    let handle = record.get(20..handle_end)?;
    let rest = record.get(handle_end..)?;
    let name = rest
        .iter()
        .position(|&b| b == 0)
        .map(|end| os_string(&rest[..end]));
    Some((FileHandle::new(fsid, handle_type, handle), name))
}

/// Parses what one `read` of a fanotify group returned: whole events, each a metadata block
/// and its info records (FAN_REPORT_DFID_NAME layout, linux/fanotify.h).
pub fn parse(buffer: &[u8]) -> Result<Vec<WatchEvent>, ParseError> {
    let bad = |what: &str, at: usize| ParseError(format!("{what} at byte {at}"));
    let mut events = Vec::new();
    let mut at = 0;
    while at < buffer.len() {
        let event = buffer.get(at..).ok_or_else(|| bad("truncated event", at))?;
        let len = u32_at(event, 0).ok_or_else(|| bad("truncated metadata", at))? as usize;
        if event.get(4) != Some(&METADATA_VERSION) {
            return Err(bad("unknown metadata version", at));
        }
        let meta_len = u16_at(event, 6).ok_or_else(|| bad("truncated metadata", at))? as usize;
        let m = u64_at(event, 8).ok_or_else(|| bad("truncated metadata", at))?;
        if len < METADATA_LEN || meta_len < METADATA_LEN || meta_len > len || len > event.len() {
            return Err(bad("bad event length", at));
        }
        let mut entry = None;
        let mut old = None;
        let mut new = None;
        let mut info = meta_len;
        while info < len {
            let kind = event[info];
            let info_len =
                u16_at(event, info + 2).ok_or_else(|| bad("truncated info", at + info))? as usize;
            if info_len < 4 || info + info_len > len {
                return Err(bad("bad info length", at + info));
            }
            let record = &event[info..info + info_len];
            match kind {
                INFO_DFID_NAME | INFO_DFID | INFO_FID => {
                    let (handle, name) =
                        fid_record(record).ok_or_else(|| bad("bad fid record", at + info))?;
                    if kind != INFO_FID {
                        entry = Some((handle, name.unwrap_or_else(|| ".".into())));
                    }
                }
                INFO_OLD_DFID_NAME => old = fid_record(record),
                INFO_NEW_DFID_NAME => new = fid_record(record),
                _ => {}
            }
            info += info_len;
        }
        if m & mask::Q_OVERFLOW != 0 {
            events.push(WatchEvent::Overflow);
        } else if m & mask::RENAME != 0 {
            match (old, new) {
                (Some((from_dir, Some(from_name))), Some((to_dir, Some(to_name)))) => {
                    events.push(WatchEvent::Rename {
                        mask: m,
                        from_dir,
                        from_name,
                        to_dir,
                        to_name,
                    });
                }
                _ => return Err(bad("rename without both names", at)),
            }
        } else if let Some((dir, name)) = entry {
            events.push(WatchEvent::Entry { mask: m, dir, name });
        }
        at += len;
    }
    Ok(events)
}

#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        ffi::CString,
        io,
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
            unix::ffi::OsStrExt,
        },
        path::{Path, PathBuf},
        sync::{Arc, Mutex, mpsc},
        thread::JoinHandle,
        time::{Duration, Instant},
    };

    use crate::{
        pending,
        watcher::{
            FileHandle, GenerationFile, Generations, HandleResolver, Resolved, Router, RouterStats,
            WatchedLayer, mask, touch_heartbeat,
        },
    };

    const FAN_CLOEXEC: libc::c_uint = 0x01;
    const FAN_NONBLOCK: libc::c_uint = 0x02;
    const FAN_CLASS_NOTIF: libc::c_uint = 0x00;
    const FAN_REPORT_DFID_NAME: libc::c_uint = 0x0c00;
    const FAN_MARK_ADD: libc::c_uint = 0x01;
    const FAN_MARK_FILESYSTEM: libc::c_uint = 0x100;
    const MAX_HANDLE_SZ: usize = 128;

    fn c_path(path: &Path) -> io::Result<CString> {
        CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path holds a NUL byte"))
    }

    /// Whether this kernel and filesystem can host the watcher.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub enum Support {
        Available,
        /// Capture falls back to a scan at every checkpoint.
        NoWatcher {
            reason: String,
        },
    }

    fn init() -> io::Result<OwnedFd> {
        // SAFETY: plain syscall wrapper; a non-negative result is a new descriptor we own.
        let fd = unsafe {
            libc::fanotify_init(
                FAN_CLASS_NOTIF | FAN_CLOEXEC | FAN_NONBLOCK | FAN_REPORT_DFID_NAME,
                (libc::O_RDONLY | libc::O_LARGEFILE) as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just returned by the kernel and nothing else owns it.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn mark(fd: &OwnedFd, volume: &Path) -> io::Result<()> {
        let path = c_path(volume)?;
        // SAFETY: `fd` is a fanotify group; `path` is NUL-terminated.
        let status = unsafe {
            libc::fanotify_mark(
                fd.as_raw_fd(),
                FAN_MARK_ADD | FAN_MARK_FILESYSTEM,
                mask::WATCHED,
                libc::AT_FDCWD,
                path.as_ptr(),
            )
        };
        if status != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Opens the watcher's mark on the filesystem holding `volume`: what the setup helper does.
    /// Needs CAP_SYS_ADMIN.
    pub fn open_mark(volume: &Path) -> io::Result<OwnedFd> {
        let fd = init()?;
        mark(&fd, volume)?;
        Ok(fd)
    }

    /// Probes for every feature the watcher needs on `volume` (setup runs this as root).
    pub fn probe(volume: &Path) -> Support {
        let no = |reason: String| Support::NoWatcher { reason };
        let fd = match init() {
            Ok(fd) => fd,
            Err(e) if e.raw_os_error() == Some(libc::EPERM) => {
                return no(
                    "opening a fanotify mark needs CAP_SYS_ADMIN (javelin setup's helper)".into(),
                );
            }
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {
                return no("this kernel can't report folder handles and names (FAN_REPORT_DFID_NAME, Linux 5.9)".into());
            }
            Err(e) => return no(format!("fanotify_init failed: {e}")),
        };
        match mark(&fd, volume) {
            Ok(()) => Support::Available,
            Err(e) if e.raw_os_error() == Some(libc::EPERM) => {
                no("a filesystem mark needs CAP_SYS_ADMIN (javelin setup's helper)".into())
            }
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => no(
                "this kernel has no rename events or filesystem marks (FAN_RENAME, Linux 5.17)"
                    .into(),
            ),
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::ENODEV | libc::EOPNOTSUPP | libc::EXDEV)
                ) =>
            {
                no(format!(
                    "{} can't report file handles: {e}",
                    volume.display()
                ))
            }
            Err(e) => no(format!("fanotify_mark failed on {}: {e}", volume.display())),
        }
    }

    fn fsid_of(fd: RawFd) -> io::Result<[u8; 8]> {
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: `stat` is a writable statfs; `fd` is open.
        if unsafe { libc::fstatfs(fd, &mut stat) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fsid_t is two C ints, 8 bytes, the layout the kernel reports in events.
        Ok(unsafe { std::mem::transmute::<libc::fsid_t, [u8; 8]>(stat.f_fsid) })
    }

    #[repr(C)]
    struct RawHandle {
        handle_bytes: u32,
        handle_type: i32,
        f_handle: [u8; MAX_HANDLE_SZ],
    }

    /// The handle of a folder, as fanotify reports it: what a scan records with
    /// `name_to_handle_at` and hands to [Watcher::add_handles].
    pub fn handle_of(path: &Path) -> io::Result<FileHandle> {
        let c = c_path(path)?;
        let mut raw = RawHandle {
            handle_bytes: MAX_HANDLE_SZ as u32,
            handle_type: 0,
            f_handle: [0; MAX_HANDLE_SZ],
        };
        let mut mount_id: libc::c_int = 0;
        // SAFETY: `raw` is a file_handle with room for MAX_HANDLE_SZ bytes, as declared in
        // handle_bytes; `c` is NUL-terminated.
        let status = unsafe {
            libc::syscall(
                libc::SYS_name_to_handle_at,
                libc::AT_FDCWD,
                c.as_ptr(),
                &raw mut raw,
                &raw mut mount_id,
                0,
            )
        };
        if status != 0 {
            return Err(io::Error::last_os_error());
        }
        let dir = std::fs::File::open(path)?;
        let fsid = fsid_of(dir.as_raw_fd())?;
        let len = (raw.handle_bytes as usize).min(MAX_HANDLE_SZ);
        Ok(FileHandle::new(fsid, raw.handle_type, &raw.f_handle[..len]))
    }

    /// Resolves folder handles by opening them (needs CAP_DAC_READ_SEARCH: root in tests and
    /// on the VM; the setup helper in production).
    #[derive(Debug)]
    pub struct OpenByHandle {
        mount: OwnedFd,
        fsid: [u8; 8],
    }

    impl OpenByHandle {
        /// A resolver for the filesystem holding `volume`.
        pub fn new(volume: &Path) -> io::Result<Self> {
            let c = c_path(volume)?;
            // SAFETY: `c` is NUL-terminated; a non-negative result is a descriptor we own.
            let fd = unsafe {
                libc::open(
                    c.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `fd` was just opened and nothing else owns it.
            let mount = unsafe { OwnedFd::from_raw_fd(fd) };
            let fsid = fsid_of(mount.as_raw_fd())?;
            Ok(Self { mount, fsid })
        }
    }

    impl HandleResolver for OpenByHandle {
        fn resolve(&mut self, handle: &FileHandle) -> Resolved {
            if handle.fsid() != self.fsid {
                return Resolved::Unresolvable("a handle from another filesystem".into());
            }
            let bytes = handle.handle();
            if bytes.len() > MAX_HANDLE_SZ {
                return Resolved::Unresolvable("an oversized handle".into());
            }
            let mut raw = RawHandle {
                handle_bytes: bytes.len() as u32,
                handle_type: handle.handle_type(),
                f_handle: [0; MAX_HANDLE_SZ],
            };
            raw.f_handle[..bytes.len()].copy_from_slice(bytes);
            // SAFETY: `raw` is a valid file_handle of handle_bytes bytes; the mount descriptor
            // is open for the life of self.
            let fd = unsafe {
                libc::syscall(
                    libc::SYS_open_by_handle_at,
                    self.mount.as_raw_fd(),
                    &raw mut raw,
                    libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                let error = io::Error::last_os_error();
                return match error.raw_os_error() {
                    Some(libc::ESTALE | libc::ENOENT) => Resolved::Stale,
                    _ => Resolved::Unresolvable(format!("open_by_handle_at: {error}")),
                };
            }
            // SAFETY: the kernel just returned this descriptor.
            let fd = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
            match std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd())) {
                Ok(path) if path.as_os_str().as_bytes().ends_with(b" (deleted)") => Resolved::Stale,
                Ok(path) => Resolved::Path(path),
                Err(error) => Resolved::Unresolvable(format!("readlink: {error}")),
            }
        }
    }

    /// How the sender configures its watcher. All folders explicit.
    #[derive(Clone, Debug)]
    pub struct WatcherConfig {
        /// The watcher's state folder on the volume: generation and heartbeat files. Events
        /// under it are dropped.
        pub state: PathBuf,
        /// Folders whose events are dropped: the store, the trash, build folders, spare clones.
        pub drops: Vec<PathBuf>,
        /// How often the heartbeat file is touched while idle.
        pub heartbeat_every: Duration,
        /// Bytes per read of the group.
        pub read_buffer: usize,
    }

    impl WatcherConfig {
        pub fn new(state: &Path) -> Self {
            Self {
                state: state.to_path_buf(),
                drops: Vec::new(),
                heartbeat_every: Duration::from_secs(1),
                read_buffer: 256 * 1024,
            }
        }
    }

    /// What the watcher has done so far.
    #[derive(Clone, Debug, Default)]
    pub struct WatcherStatus {
        pub generation: u64,
        pub router: RouterStats,
        pub reads: u64,
        pub bytes: u64,
        pub appends: u64,
        pub append_errors: u64,
        pub parse_errors: u64,
        /// Set when the reader thread stopped on an error.
        pub error: Option<String>,
    }

    enum Command {
        Layers(Vec<WatchedLayer>),
        Handles(Vec<(FileHandle, PathBuf)>),
        Stop,
    }

    /// The fanotify watcher, owned and driven by the sender. A dedicated thread reads the
    /// group, routes events and appends to pending files; it never waits on uploads or
    /// deletes, and it touches the heartbeat file. Each start is a new watch generation.
    pub struct Watcher {
        thread: Option<JoinHandle<()>>,
        commands: mpsc::Sender<Command>,
        wake: OwnedFd,
        status: Arc<Mutex<WatcherStatus>>,
    }

    fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [0; 2];
        // SAFETY: `fds` has room for two descriptors.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both were just created and nothing else owns them.
        Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    }

    fn set_nonblocking(fd: &OwnedFd) -> io::Result<()> {
        // SAFETY: fcntl on an open descriptor.
        let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
        if flags < 0
            || unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    impl Watcher {
        /// Starts watching with a mark handed in from outside (the setup helper, or
        /// [open_mark] as root). Takes the next watch generation before reading anything.
        pub fn start(
            mark: OwnedFd,
            resolver: Box<dyn HandleResolver>,
            config: WatcherConfig,
        ) -> io::Result<Self> {
            set_nonblocking(&mark)?;
            let mut generations = GenerationFile::open(&config.state)?;
            let generation = generations.next()?;
            let mut drops = config.drops.clone();
            drops.push(config.state.clone());
            let router = Router::new(generation, drops);
            touch_heartbeat(&config.state)?;
            let (wake_read, wake) = pipe()?;
            let (commands, receiver) = mpsc::channel();
            let status = Arc::new(Mutex::new(WatcherStatus {
                generation,
                ..WatcherStatus::default()
            }));
            let thread = std::thread::Builder::new()
                .name("javelin-watcher".into())
                .spawn({
                    let status = Arc::clone(&status);
                    move || {
                        let mut reader = Reader {
                            mark,
                            wake: wake_read,
                            receiver,
                            router,
                            resolver,
                            generations,
                            config,
                            status,
                            last_beat: Instant::now(),
                        };
                        if let Err(error) = reader.run() {
                            reader.lock_status().error = Some(error.to_string());
                        }
                    }
                })?;
            Ok(Self {
                thread: Some(thread),
                commands,
                wake,
                status,
            })
        }

        fn send(&self, command: Command) {
            // A stopped thread can't take commands; its status says why.
            let _ = self.commands.send(command);
            // SAFETY: writes one byte to the wake pipe, which the reader drains.
            unsafe { libc::write(self.wake.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
        }

        /// The Layers to route for (vcs.md: only covered ones keep events; see the router).
        pub fn set_layers(&self, layers: Vec<WatchedLayer>) {
            self.send(Command::Layers(layers));
        }

        /// Folder handles a scan recorded with [handle_of]; cached once verified.
        pub fn add_handles(&self, entries: Vec<(FileHandle, PathBuf)>) {
            self.send(Command::Handles(entries));
        }

        pub fn status(&self) -> WatcherStatus {
            self.status
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }

        /// Stops the reader thread and returns its final status.
        pub fn stop(mut self) -> WatcherStatus {
            self.send(Command::Stop);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
            self.status()
        }
    }

    impl Drop for Watcher {
        fn drop(&mut self) {
            if let Some(thread) = self.thread.take() {
                self.send(Command::Stop);
                let _ = thread.join();
            }
        }
    }

    struct Reader {
        mark: OwnedFd,
        wake: OwnedFd,
        receiver: mpsc::Receiver<Command>,
        router: Router,
        resolver: Box<dyn HandleResolver>,
        generations: GenerationFile,
        config: WatcherConfig,
        status: Arc<Mutex<WatcherStatus>>,
        last_beat: Instant,
    }

    impl Reader {
        fn lock_status(&self) -> std::sync::MutexGuard<'_, WatcherStatus> {
            self.status.lock().unwrap_or_else(|e| e.into_inner())
        }

        /// Touches the heartbeat when due, so it stays fresh through a long flood of events
        /// as well as while idle.
        fn beat(&mut self) -> io::Result<()> {
            if self.last_beat.elapsed() >= self.config.heartbeat_every {
                touch_heartbeat(&self.config.state)?;
                self.last_beat = Instant::now();
            }
            Ok(())
        }

        fn run(&mut self) -> io::Result<()> {
            let mut buffer = vec![0u8; self.config.read_buffer.max(4096)];
            loop {
                let wait = self
                    .config
                    .heartbeat_every
                    .saturating_sub(self.last_beat.elapsed());
                let mut fds = [
                    libc::pollfd {
                        fd: self.mark.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: self.wake.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                let timeout = wait.as_millis().min(i32::MAX as u128) as libc::c_int;
                // SAFETY: `fds` holds two pollfds for open descriptors.
                let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
                if ready < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(error);
                }
                if fds[0].revents & libc::POLLIN != 0 && self.drain(&mut buffer)? {
                    return Ok(());
                }
                if fds[1].revents & libc::POLLIN != 0 {
                    let mut sink = [0u8; 64];
                    // SAFETY: reads into a 64-byte buffer from the non-blocking wake pipe.
                    while unsafe {
                        libc::read(self.wake.as_raw_fd(), sink.as_mut_ptr().cast(), sink.len())
                    } > 0
                    {}
                }
                if self.take_commands() {
                    return Ok(());
                }
                self.beat()?;
                let stats = self.router.stats();
                let generation = self.router.generation();
                let mut status = self.lock_status();
                status.router = stats;
                status.generation = generation;
            }
        }

        /// Applies every command sent so far. True when one was Stop.
        fn take_commands(&mut self) -> bool {
            while let Ok(command) = self.receiver.try_recv() {
                match command {
                    Command::Layers(layers) => self.router.set_layers(layers),
                    Command::Handles(entries) => {
                        self.router.add_handles(entries, self.resolver.as_mut());
                    }
                    Command::Stop => return true,
                }
            }
            false
        }

        /// Reads until the group is empty, routing each read's events as one batch. Commands
        /// are taken before each batch: a command sent before an event happened is then
        /// always in effect when that event is routed. True when a Stop was taken.
        fn drain(&mut self, buffer: &mut [u8]) -> io::Result<bool> {
            loop {
                // SAFETY: reads at most buffer.len() bytes into `buffer`.
                let read = unsafe {
                    libc::read(
                        self.mark.as_raw_fd(),
                        buffer.as_mut_ptr().cast(),
                        buffer.len(),
                    )
                };
                if read < 0 {
                    let error = io::Error::last_os_error();
                    return match error.kind() {
                        io::ErrorKind::WouldBlock => Ok(false),
                        io::ErrorKind::Interrupted => continue,
                        _ => Err(error),
                    };
                }
                if read == 0 {
                    return Ok(false);
                }
                if self.take_commands() {
                    return Ok(true);
                }
                let bytes = &buffer[..read as usize];
                {
                    let mut status = self.lock_status();
                    status.reads += 1;
                    status.bytes += bytes.len() as u64;
                }
                let events = match super::parse(bytes) {
                    Ok(events) => events,
                    Err(_) => {
                        // Unreadable events are lost events.
                        self.lock_status().parse_errors += 1;
                        vec![crate::watcher::WatchEvent::Overflow]
                    }
                };
                let batch =
                    self.router
                        .route(&events, self.resolver.as_mut(), &mut self.generations)?;
                self.beat()?;
                for (file, records) in batch.appends {
                    match pending::append(&file, &records) {
                        Ok(()) => self.lock_status().appends += 1,
                        Err(_) => {
                            // A Layer whose records can't be appended is no longer covered.
                            self.router.uncover_pending(&file);
                            self.lock_status().append_errors += 1;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs in CI as an ordinary user, and as root on the VM.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_probe_answers_for_this_process() {
        let dir = tempfile::tempdir().unwrap();
        // SAFETY: geteuid has no preconditions.
        let root = unsafe { libc::geteuid() } == 0;
        match probe(dir.path()) {
            Support::Available => assert!(root, "an ordinary user can't hold a filesystem mark"),
            Support::NoWatcher { reason } => {
                assert!(!root || !reason.contains("CAP_SYS_ADMIN"), "{reason}");
            }
        }
    }

    fn info(kind: u8, fsid: [u8; 8], handle: &[u8], name: Option<&str>) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&fsid);
        body.extend_from_slice(&(handle.len() as u32).to_ne_bytes());
        body.extend_from_slice(&1i32.to_ne_bytes());
        body.extend_from_slice(handle);
        if let Some(name) = name {
            body.extend_from_slice(name.as_bytes());
            body.push(0);
        }
        // The kernel pads records to 4 bytes.
        while (body.len() + 4) % 4 != 0 {
            body.push(0);
        }
        let mut record = vec![kind, 0];
        record.extend_from_slice(&((body.len() + 4) as u16).to_ne_bytes());
        record.extend_from_slice(&body);
        record
    }

    fn event(m: u64, infos: &[Vec<u8>]) -> Vec<u8> {
        let len = METADATA_LEN + infos.iter().map(Vec::len).sum::<usize>();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&(len as u32).to_ne_bytes());
        bytes.push(METADATA_VERSION);
        bytes.push(0);
        bytes.extend_from_slice(&(METADATA_LEN as u16).to_ne_bytes());
        bytes.extend_from_slice(&m.to_ne_bytes());
        bytes.extend_from_slice(&(-1i32).to_ne_bytes());
        bytes.extend_from_slice(&42i32.to_ne_bytes());
        for i in infos {
            bytes.extend_from_slice(i);
        }
        bytes
    }

    #[test]
    fn a_buffer_of_entry_rename_and_overflow_events_parses_in_order() {
        let fsid = [7; 8];
        let mut buffer = event(
            mask::CREATE,
            &[info(INFO_DFID_NAME, fsid, &[1; 8], Some("new.rs"))],
        );
        buffer.extend(event(
            mask::RENAME | mask::ONDIR,
            &[
                info(INFO_OLD_DFID_NAME, fsid, &[1; 8], Some("src")),
                info(INFO_NEW_DFID_NAME, fsid, &[2; 12], Some("lib")),
            ],
        ));
        buffer.extend(event(
            mask::ATTRIB | mask::ONDIR,
            &[info(INFO_DFID, fsid, &[3; 8], None)],
        ));
        buffer.extend(event(mask::Q_OVERFLOW, &[]));
        let dir = |n: u8, len: usize| FileHandle::new(fsid, 1, &vec![n; len]);
        assert_eq!(
            parse(&buffer).unwrap(),
            [
                WatchEvent::Entry {
                    mask: mask::CREATE,
                    dir: dir(1, 8),
                    name: "new.rs".into()
                },
                WatchEvent::Rename {
                    mask: mask::RENAME | mask::ONDIR,
                    from_dir: dir(1, 8),
                    from_name: "src".into(),
                    to_dir: dir(2, 12),
                    to_name: "lib".into()
                },
                WatchEvent::Entry {
                    mask: mask::ATTRIB | mask::ONDIR,
                    dir: dir(3, 8),
                    name: ".".into()
                },
                WatchEvent::Overflow,
            ]
        );
    }

    #[test]
    fn truncated_or_malformed_buffers_are_refused() {
        let good = event(
            mask::MODIFY,
            &[info(INFO_DFID_NAME, [1; 8], &[1; 8], Some("x"))],
        );
        assert!(parse(&good[..good.len() - 1]).is_err());
        assert!(parse(&good[..10]).is_err());
        let mut wrong_version = good.clone();
        wrong_version[4] = 2;
        assert!(parse(&wrong_version).is_err());
        let mut bad_info = good.clone();
        bad_info[METADATA_LEN + 2] = 200;
        assert!(parse(&bad_info).is_err());
        let half_rename = event(
            mask::RENAME,
            &[info(INFO_OLD_DFID_NAME, [1; 8], &[1; 8], Some("a"))],
        );
        assert!(parse(&half_rename).is_err());
        assert_eq!(parse(&[]).unwrap(), []);
    }
}
