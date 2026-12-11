//! Starting the sender (vcs.md section 3): any Javelin invocation with a start reason calls
//! [`ensure_running`], which starts a detached sender if the sender lock is free and never
//! waits for it. Two starters racing produce one sender: each new sender takes the lock or
//! exits.

use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime},
};

use javelin_os::{FileLock, ProcessRef};

use crate::sender::SenderPaths;

/// The spec's one list of reasons to start the sender (vcs.md section 3).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartReason {
    FirstSave,
    LayerCreate,
    /// The first admitted clone, scan or build.
    AdmittedWork,
    TrashNotEmpty,
    QueueNotEmpty,
}

/// How to start a sender process: the program and its arguments.
#[derive(Clone, Debug)]
pub struct Launch {
    pub program: PathBuf,
    pub args: Vec<OsString>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Ensured {
    /// A sender holds the lock.
    Running,
    Started {
        pid: u32,
    },
    /// The sender's watcher heartbeat was stale; it was killed and a new one started.
    Restarted {
        killed: u32,
        pid: u32,
    },
}

/// A watcher heartbeat this old means the sender's watcher is stuck (vcs.md section 7,
/// "Linux watcher"): the next invocation kills the sender.
pub const HEARTBEAT_STALE: Duration = Duration::from_secs(30);

/// Starts a sender if none holds the lock. Costs one lock probe when a sender is alive.
pub fn ensure_running(
    paths: &SenderPaths,
    launch: &Launch,
    _reason: StartReason,
) -> io::Result<Ensured> {
    match FileLock::try_acquire(&paths.lock)? {
        Some(probe) => {
            drop(probe);
            Ok(Ensured::Started {
                pid: spawn(launch)?,
            })
        }
        None => {
            let Some(killed) = kill_if_stuck(paths)? else {
                return Ok(Ensured::Running);
            };
            // The killed holder's lock goes with it; wait that moment so the new sender finds
            // the lock free.
            drop(FileLock::acquire_within(
                &paths.lock,
                Duration::from_secs(2),
            )?);
            Ok(Ensured::Restarted {
                killed,
                pid: spawn(launch)?,
            })
        }
    }
}

fn spawn(launch: &Launch) -> io::Result<u32> {
    let mut command = Command::new(&launch.program);
    command
        .args(&launch.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own process group: a harness that kills the hook's group on exit leaves it.
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    let mut child = command.spawn()?;
    let pid = child.id();
    // Reaped on a thread, so a long-lived starter leaves no zombie and never waits for it.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(pid)
}

/// The holder named in the lock file, if it is still that process.
fn holder(lock: &Path) -> io::Result<Option<ProcessRef>> {
    let text = match fs::read_to_string(lock) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut fields = text.split_whitespace().map(str::parse::<u64>);
    let (Some(Ok(pid)), Some(Ok(start))) = (fields.next(), fields.next()) else {
        return Ok(None);
    };
    let process = ProcessRef {
        pid: pid as u32,
        start,
    };
    Ok(process.is_alive().then_some(process))
}

fn heartbeat_stale(heartbeat: &Path) -> io::Result<bool> {
    let modified = match fs::metadata(heartbeat) {
        Ok(meta) => meta.modified()?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    Ok(SystemTime::now()
        .duration_since(modified)
        .is_ok_and(|age| age >= HEARTBEAT_STALE))
}

#[cfg(unix)]
fn kill_if_stuck(paths: &SenderPaths) -> io::Result<Option<u32>> {
    if !heartbeat_stale(&paths.heartbeat)? {
        return Ok(None);
    }
    let Some(process) = holder(&paths.lock)? else {
        return Ok(None);
    };
    // SAFETY: kill takes a process ID and a signal number and touches no memory. The ID was
    // just checked against its start time, so it is the sender, not a reused ID.
    if unsafe { libc::kill(process.pid as libc::pid_t, libc::SIGKILL) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let _ = fs::remove_file(&paths.heartbeat);
    Ok(Some(process.pid))
}

#[cfg(not(unix))]
fn kill_if_stuck(paths: &SenderPaths) -> io::Result<Option<u32>> {
    // The watcher whose heartbeat this is runs only on Linux.
    let _ = (holder(&paths.lock)?, heartbeat_stale(&paths.heartbeat)?);
    Ok(None)
}

/// The Linux watcher's reader thread calls this to show it is alive.
pub fn touch_heartbeat(path: &Path) -> io::Result<()> {
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?
        .set_modified(SystemTime::now())
}

/// Has a running sender look at the queue now (a checkpoint's "send through this position"
/// request). Never blocks, and does nothing when no sender is listening.
pub fn wake_sender(wake: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::net::UnixDatagram;
        if let Ok(socket) = UnixDatagram::unbound() {
            let _ = socket.set_nonblocking(true);
            let _ = socket.send_to(b"w", wake);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = wake;
    }
}

/// How the sender sleeps between steps: on its wake socket where there is one, so a poke or a
/// finished upload ends the wait at once; elsewhere in short slices.
pub(crate) struct Waker {
    #[cfg(unix)]
    socket: Option<std::os::unix::net::UnixDatagram>,
}

/// Without a wake socket the sender rechecks this often.
#[cfg(not(unix))]
const POLL: Duration = Duration::from_millis(250);

impl Waker {
    pub(crate) fn bind(path: &Path) -> Self {
        #[cfg(unix)]
        {
            // The caller holds the sender lock, so a socket file here is a dead sender's.
            let _ = fs::remove_file(path);
            let socket = std::os::unix::net::UnixDatagram::bind(path).ok();
            // A socket file left behind is harmless: a poke to it finds no listener, and the
            // next sender replaces it.
            Self { socket }
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Self {}
        }
    }

    pub(crate) fn wait(&self, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        #[cfg(unix)]
        if let Some(socket) = &self.socket {
            let mut buf = [0u8; 16];
            if socket.set_read_timeout(Some(duration)).is_ok() && socket.recv(&mut buf).is_ok() {
                // Several pokes are one wake.
                let _ = socket.set_nonblocking(true);
                while socket.recv(&mut buf).is_ok() {}
                let _ = socket.set_nonblocking(false);
            }
            return;
        }
        #[cfg(unix)]
        std::thread::sleep(duration.min(Duration::from_millis(250)));
        #[cfg(not(unix))]
        std::thread::sleep(duration.min(POLL));
    }
}
