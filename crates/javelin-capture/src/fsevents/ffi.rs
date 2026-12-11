//! The few CoreServices, CoreFoundation and libdispatch calls the reader needs. Everything
//! unsafe in the FSEvents reader lives here, behind [read_events].

use std::{
    ffi::{CStr, OsStr, c_char, c_void},
    io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

type CFIndex = isize;
type CFRef = *const c_void;
type StreamRef = *mut c_void;
type DispatchQueue = *mut c_void;

#[repr(C)]
struct StreamContext {
    version: CFIndex,
    info: *mut c_void,
    retain: Option<extern "C" fn(*const c_void) -> *const c_void>,
    release: Option<extern "C" fn(*const c_void)>,
    copy_description: Option<extern "C" fn(*const c_void) -> CFRef>,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CFUUIDBytes {
    bytes: [u8; 16],
}

type Callback = extern "C" fn(
    stream: StreamRef,
    info: *mut c_void,
    count: usize,
    paths: *mut c_void,
    flags: *const u32,
    ids: *const u64,
);

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeArrayCallBacks: c_void;
    fn CFStringCreateWithBytes(
        alloc: CFRef,
        bytes: *const u8,
        len: CFIndex,
        encoding: u32,
        external: u8,
    ) -> CFRef;
    fn CFArrayCreate(
        alloc: CFRef,
        values: *const CFRef,
        count: CFIndex,
        callbacks: *const c_void,
    ) -> CFRef;
    fn CFRelease(value: CFRef);
    fn CFUUIDGetUUIDBytes(uuid: CFRef) -> CFUUIDBytes;
}

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn FSEventStreamCreate(
        alloc: CFRef,
        callback: Callback,
        context: *const StreamContext,
        paths: CFRef,
        since: u64,
        latency: f64,
        flags: u32,
    ) -> StreamRef;
    fn FSEventStreamSetDispatchQueue(stream: StreamRef, queue: DispatchQueue);
    fn FSEventStreamStart(stream: StreamRef) -> u8;
    fn FSEventStreamFlushSync(stream: StreamRef);
    fn FSEventStreamStop(stream: StreamRef);
    fn FSEventStreamInvalidate(stream: StreamRef);
    fn FSEventStreamRelease(stream: StreamRef);
    fn FSEventsGetCurrentEventId() -> u64;
    fn FSEventsCopyUUIDForDevice(dev: libc::dev_t) -> CFRef;
}

unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> DispatchQueue;
    fn dispatch_release(object: *mut c_void);
}

const UTF8: u32 = 0x0800_0100;
const CREATE_NO_DEFER: u32 = 0x02;
const CREATE_FILE_EVENTS: u32 = 0x10;

/// Event flags the reader acts on (FSEvents.h).
pub const MUST_SCAN_SUBDIRS: u32 = 0x01;
pub const USER_DROPPED: u32 = 0x02;
pub const KERNEL_DROPPED: u32 = 0x04;
pub const IDS_WRAPPED: u32 = 0x08;
pub const HISTORY_DONE: u32 = 0x10;
pub const ROOT_CHANGED: u32 = 0x20;
pub const MOUNT: u32 = 0x40;
pub const UNMOUNT: u32 = 0x80;

/// The newest event ID the system has handed out. IDs are system-wide and only rise.
pub fn current_event_id() -> u64 {
    // SAFETY: no arguments; reads fseventsd's counter.
    unsafe { FSEventsGetCurrentEventId() }
}

/// The identity of a device's FSEvents history. It changes whenever that history is reset
/// (the store was deleted or purged, the volume was reformatted), which makes every saved
/// event ID for the device meaningless. None when the device keeps no history.
pub fn history_uuid(dev: libc::dev_t) -> Option<[u8; 16]> {
    // SAFETY: any device number is accepted; a device without a store returns null.
    let uuid = unsafe { FSEventsCopyUUIDForDevice(dev) };
    if uuid.is_null() {
        return None;
    }
    // SAFETY: `uuid` is a live CFUUID we own (the Copy rule) and release right after.
    let bytes = unsafe { CFUUIDGetUUIDBytes(uuid) };
    unsafe { CFRelease(uuid) };
    Some(bytes.bytes)
}

/// One event as FSEvents delivered it.
#[derive(Clone, Debug)]
pub struct RawEvent {
    pub id: u64,
    pub flags: u32,
    pub path: PathBuf,
}

#[derive(Default)]
struct Collected {
    events: Vec<RawEvent>,
    history_done: bool,
}

struct Shared {
    collected: Mutex<Collected>,
    changed: Condvar,
}

extern "C" fn on_events(
    _stream: StreamRef,
    info: *mut c_void,
    count: usize,
    paths: *mut c_void,
    flags: *const u32,
    ids: *const u64,
) {
    // SAFETY: `info` is the `Shared` the stream was created with, kept alive by the thread
    // that owns the stream until after the stream is invalidated.
    let shared = unsafe { &*(info as *const Shared) };
    let paths = paths as *const *const c_char;
    let mut collected = shared.collected.lock().unwrap_or_else(|e| e.into_inner());
    for i in 0..count {
        // SAFETY: without kFSEventStreamCreateFlagUseCFTypes, `paths` is an array of `count`
        // C strings, and `flags` and `ids` hold `count` entries each, valid during this call.
        let (path, flag, id) = unsafe {
            (
                CStr::from_ptr(*paths.add(i)).to_bytes(),
                *flags.add(i),
                *ids.add(i),
            )
        };
        if flag & HISTORY_DONE != 0 {
            collected.history_done = true;
            continue;
        }
        collected.events.push(RawEvent {
            id,
            flags: flag,
            path: PathBuf::from(OsStr::from_bytes(path)),
        });
    }
    drop(collected);
    shared.changed.notify_all();
}

extern "C" fn retain_shared(info: *const c_void) -> *const c_void {
    // SAFETY: `info` came from Arc::as_ptr on a live Arc<Shared>; the stream's reference is
    // one more strong count, given back in release_shared.
    unsafe { Arc::increment_strong_count(info as *const Shared) };
    info
}

extern "C" fn release_shared(info: *const c_void) {
    // SAFETY: balances one retain_shared call.
    unsafe { Arc::decrement_strong_count(info as *const Shared) };
}

struct Stream {
    stream: StreamRef,
    queue: DispatchQueue,
}

// SAFETY: an FSEventStreamRef scheduled on a dispatch queue may be flushed, stopped and
// released from any thread; only one thread touches it at a time here.
unsafe impl Send for Stream {}

impl Stream {
    fn close(self) {
        // SAFETY: the stream was scheduled on `queue`; stop, invalidate and release is the
        // documented teardown, after which no callback runs. Then the queue is released.
        unsafe {
            FSEventStreamStop(self.stream);
            FSEventStreamInvalidate(self.stream);
            FSEventStreamRelease(self.stream);
            dispatch_release(self.queue);
        }
    }
}

fn release_all(values: Vec<CFRef>) {
    for value in values {
        // SAFETY: each value is a live CF object this function's caller created.
        unsafe { CFRelease(value) };
    }
}

fn cf_array_of_paths(paths: &[PathBuf]) -> io::Result<CFRef> {
    let mut strings = Vec::with_capacity(paths.len());
    for path in paths {
        let bytes = path.as_os_str().as_bytes();
        // SAFETY: `bytes` is valid for its length; the string copies them.
        let string = unsafe {
            CFStringCreateWithBytes(
                std::ptr::null(),
                bytes.as_ptr(),
                bytes.len() as CFIndex,
                UTF8,
                0,
            )
        };
        if string.is_null() {
            release_all(strings);
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not UTF-8", path.display()),
            ));
        }
        strings.push(string);
    }
    // SAFETY: `strings` holds live CFStrings; the array retains them, so ours are released
    // right after.
    let array = unsafe {
        CFArrayCreate(
            std::ptr::null(),
            strings.as_ptr(),
            strings.len() as CFIndex,
            &raw const kCFTypeArrayCallBacks,
        )
    };
    release_all(strings);
    if array.is_null() {
        return Err(io::Error::other("CFArrayCreate failed"));
    }
    Ok(array)
}

/// How long a stream may go on in the background after its reader gave up on it, before it
/// is torn down anyway.
const ABANDONED_LIMIT: Duration = Duration::from_secs(30);

/// How a read of the event stream ended.
#[derive(Debug)]
pub enum Outcome {
    /// History was replayed, the marker came back and the stream was flushed. `events` holds
    /// everything delivered; every event with an ID up to `boundary` is among them.
    Done {
        events: Vec<RawEvent>,
        boundary: u64,
        /// How long history replay, the marker's round trip and the flush took.
        phases: [Duration; 3],
    },
    /// fseventsd was still replaying history at the deadline.
    HistoryTimeout,
    /// History was done, but the marker's event did not come back by the deadline.
    BoundaryTimeout,
}

const PHASE_HISTORY: u8 = 0;
const PHASE_BOUNDARY: u8 = 1;

/// Reads every event under `paths` after event `since`, up to a proven boundary.
///
/// The boundary is a marker file: after history replay ends, the reader writes `marker`
/// (a fresh name inside a watched folder) and waits for its event. fseventsd assigns IDs in
/// the order the kernel reported changes, and a stream delivers in ID order, so once the
/// marker's event arrives every earlier change has been delivered. A flush alone is not
/// proof: measured on macOS 27, a write made just before a fresh stream started was missing
/// after FSEventStreamFlushSync in 174 of 200 tries, and present 300 ms later. The stream is
/// still flushed after the marker, as the spec asks. The marker file is removed afterwards.
///
/// The replay, the marker wait and the flush run on their own thread, which owns the stream
/// and always tears it down, so a slow fseventsd never holds the caller past `deadline`.
pub fn read_events(
    paths: &[PathBuf],
    since: u64,
    marker: &Path,
    deadline: Instant,
) -> io::Result<Outcome> {
    let shared = Arc::new(Shared {
        collected: Mutex::new(Collected::default()),
        changed: Condvar::new(),
    });
    let array = cf_array_of_paths(paths)?;
    let context = StreamContext {
        version: 0,
        info: Arc::as_ptr(&shared) as *mut c_void,
        retain: Some(retain_shared),
        release: Some(release_shared),
        copy_description: None,
    };
    // SAFETY: the callback matches FSEventStreamCallback and the context is copied by the
    // call. The stream holds its own reference to `info` through retain and release, so a
    // callback block still queued after teardown never sees freed state.
    let stream = unsafe {
        FSEventStreamCreate(
            std::ptr::null(),
            on_events,
            &context,
            array,
            since,
            0.0,
            CREATE_NO_DEFER | CREATE_FILE_EVENTS,
        )
    };
    // SAFETY: the stream copied the array.
    unsafe { CFRelease(array) };
    if stream.is_null() {
        return Err(io::Error::other("FSEventStreamCreate failed"));
    }
    // SAFETY: the label is NUL-terminated; a null attribute makes a serial queue. The stream
    // is fresh and not yet started.
    let queue = unsafe { dispatch_queue_create(c"javelin.fsevents".as_ptr(), std::ptr::null()) };
    unsafe { FSEventStreamSetDispatchQueue(stream, queue) };
    let owned = Stream { stream, queue };
    // SAFETY: the stream has a queue and has not been started.
    if unsafe { FSEventStreamStart(stream) } == 0 {
        owned.close();
        return Err(io::Error::other("FSEventStreamStart failed"));
    }

    let phase = Arc::new(std::sync::atomic::AtomicU8::new(PHASE_HISTORY));
    let done = Arc::new((Mutex::new(None::<Outcome>), Condvar::new()));
    std::thread::Builder::new()
        .name("javelin-fsevents".into())
        .spawn({
            let marker = marker.to_path_buf();
            let shared = Arc::clone(&shared);
            let done = Arc::clone(&done);
            let phase = Arc::clone(&phase);
            move || {
                // Never give up before the caller does.
                let limit = deadline.max(Instant::now() + ABANDONED_LIMIT);
                let outcome = finish(&owned, &shared, &marker, &phase, limit);
                owned.close();
                let _ = std::fs::remove_file(&marker);
                *done.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
                done.1.notify_all();
            }
        })?;

    let mut result = done.0.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if let Some(outcome) = result.take() {
            return Ok(outcome);
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(match phase.load(std::sync::atomic::Ordering::Acquire) {
                PHASE_HISTORY => Outcome::HistoryTimeout,
                _ => Outcome::BoundaryTimeout,
            });
        }
        result = done
            .1
            .wait_timeout(result, deadline - now)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

fn finish(
    stream: &Stream,
    shared: &Shared,
    marker: &Path,
    phase: &std::sync::atomic::AtomicU8,
    limit: Instant,
) -> Outcome {
    let start = Instant::now();
    if !wait_until(shared, limit, |c| c.history_done) {
        return Outcome::HistoryTimeout;
    }
    let history = start.elapsed();
    phase.store(PHASE_BOUNDARY, std::sync::atomic::Ordering::Release);
    if std::fs::write(marker, b"").is_err() {
        return Outcome::BoundaryTimeout;
    }
    if !wait_until(shared, limit, |c| c.events.iter().any(|e| e.path == marker)) {
        return Outcome::BoundaryTimeout;
    }
    let round_trip = start.elapsed() - history;
    // SAFETY: the stream is started and only this thread uses it.
    unsafe { FSEventStreamFlushSync(stream.stream) };
    let flush = start.elapsed() - history - round_trip;
    let mut collected = shared.collected.lock().unwrap_or_else(|e| e.into_inner());
    let events = std::mem::take(&mut collected.events);
    let boundary = events.iter().find(|e| e.path == marker).map_or(0, |e| e.id);
    Outcome::Done {
        events,
        boundary,
        phases: [history, round_trip, flush],
    }
}

fn wait_until(shared: &Shared, limit: Instant, ready: impl Fn(&Collected) -> bool) -> bool {
    let mut collected = shared.collected.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if ready(&collected) {
            return true;
        }
        let now = Instant::now();
        if now >= limit {
            return false;
        }
        collected = shared
            .changed
            .wait_timeout(collected, limit - now)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

/// The device a path lives on.
pub fn device_of(path: &Path) -> io::Result<libc::dev_t> {
    use std::os::unix::fs::MetadataExt;
    Ok(std::fs::metadata(path)?.dev() as libc::dev_t)
}
