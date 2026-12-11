//! A Layer's pending file: paths that something durably marked dirty for the Layer's next
//! save-lock taker (vcs.md section 7). Three writers append to it: a hook that can't get the
//! save lock in 5 ms, a journal read that routes another Layer's changes (the FSEvents reader,
//! the Linux watcher), and the mapped-write pass. Whoever holds the save lock drains it. This
//! is the Layer's one pending file and its one format.
//!
//! The format is one record per line, so concurrent appenders never interleave: each batch
//! goes out in one `O_APPEND` write. A line is a one-letter tag, a space and an escaped
//! payload (`\\` and newline escaped), so any path, including one with a newline, round-trips.
//!
//! The drain protocol: many appenders, one drainer (the save-lock holder). Appenders hold a
//! shared lock on the sibling `<name>.lock` for the length of one write; the drainer takes it
//! exclusively only to rename the file aside (`<name>.drain.<pid>.<n>`), so no append is lost
//! in a rename, and a journal reader appending during a drain lands in the fresh file. The
//! renamed file is deleted only after its records were saved ([`Drained::done`]), so a killed
//! drainer leaves it for the next one, who sweeps every leftover first.
//!
//! - `p <path>`: the path changed (created, written, renamed, removed, metadata).
//! - `r <folder>`: reconcile this folder's whole subtree (it was moved, deleted, or flagged
//!   must-scan-subfolders). The folder may no longer exist.
//! - `h <path>`: a process has this file mapped for writing; hash it, don't trust its stat.
//! - `u <reason>`: coverage was lost for an unknown area; only a full scan of the Layer settles
//!   it.
//! - `s <kind> <generation> <kept-since> <name>`: the Linux watcher routed a sentinel.
//!
//! A kill can leave a torn last line. Readers skip an unterminated last line, and the next
//! appender ends it first, so a torn record never swallows the one after it.

use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

/// The pending file's name in a Layer's control folder.
pub const PENDING: &str = "pending";

/// What a sentinel stands for in the Linux watcher's coverage protocol (vcs.md section 7,
/// "Coverage" and "Routing").
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum SentinelKind {
    /// Written before a checkpoint's covering scan: from its routing on, the watcher keeps
    /// the Layer's events.
    Open,
    /// Written after that scan: the Layer is covered if both were routed in one generation
    /// and keep-epoch.
    Close,
    /// Written by a covered checkpoint: everything before it has been routed.
    Check,
}

impl SentinelKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Close => "close",
            Self::Check => "check",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "open" => Some(Self::Open),
            "close" => Some(Self::Close),
            "check" => Some(Self::Check),
            _ => None,
        }
    }
}

/// One routed sentinel, as the watcher recorded it.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct Sentinel {
    pub kind: SentinelKind,
    /// The sentinel file's name inside the control folder.
    pub name: String,
    /// The watch generation that routed it.
    pub generation: u64,
    /// The opening sentinel since whose routing the watcher has kept this Layer's events, or
    /// None while it was still dropping them.
    pub kept_since: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum Record {
    Path(PathBuf),
    Rescan(PathBuf),
    Hash(PathBuf),
    Unbounded(String),
    Sentinel(Sentinel),
}

fn escape(bytes: &[u8], out: &mut Vec<u8>) {
    for &byte in bytes {
        match byte {
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\n' => out.extend_from_slice(b"\\n"),
            _ => out.push(byte),
        }
    }
}

fn unescape(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut iter = bytes.iter();
    while let Some(&byte) = iter.next() {
        if byte == b'\\' {
            match iter.next()? {
                b'\\' => out.push(b'\\'),
                b'n' => out.push(b'\n'),
                _ => return None,
            }
        } else {
            out.push(byte);
        }
    }
    Some(out)
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> io::Result<&[u8]> {
    use std::os::unix::ffi::OsStrExt;
    Ok(path.as_os_str().as_bytes())
}

#[cfg(not(unix))]
fn path_bytes(path: &Path) -> io::Result<&[u8]> {
    path.to_str().map(str::as_bytes).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not valid Unicode", path.display()),
        )
    })
}

#[cfg(unix)]
fn path_from(bytes: Vec<u8>) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

#[cfg(not(unix))]
fn path_from(bytes: Vec<u8>) -> Option<PathBuf> {
    String::from_utf8(bytes).ok().map(PathBuf::from)
}

/// The bytes of one record line, newline included.
pub fn encode(record: &Record, out: &mut Vec<u8>) -> io::Result<()> {
    match record {
        Record::Path(path) => {
            out.extend_from_slice(b"p ");
            escape(path_bytes(path)?, out);
        }
        Record::Rescan(path) => {
            out.extend_from_slice(b"r ");
            escape(path_bytes(path)?, out);
        }
        Record::Hash(path) => {
            out.extend_from_slice(b"h ");
            escape(path_bytes(path)?, out);
        }
        Record::Unbounded(reason) => {
            out.extend_from_slice(b"u ");
            escape(reason.as_bytes(), out);
        }
        Record::Sentinel(sentinel) => {
            if sentinel.name.contains([' ', '\n', '\\']) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "a sentinel name has no spaces, newlines or backslashes",
                ));
            }
            let kept = sentinel.kept_since.as_deref().unwrap_or("-");
            write!(
                out,
                "s {} {} {} {}",
                sentinel.kind.as_str(),
                sentinel.generation,
                kept,
                sentinel.name
            )?;
        }
    }
    out.push(b'\n');
    Ok(())
}

/// Parses one line without its newline. None for a line that is not a record.
pub fn decode(line: &[u8]) -> Option<Record> {
    let (&tag, rest) = line.split_first()?;
    let payload = rest.strip_prefix(b" ")?;
    match tag {
        b'p' => path_from(unescape(payload)?).map(Record::Path),
        b'r' => path_from(unescape(payload)?).map(Record::Rescan),
        b'h' => path_from(unescape(payload)?).map(Record::Hash),
        b'u' => String::from_utf8(unescape(payload)?)
            .ok()
            .map(Record::Unbounded),
        b's' => {
            let text = std::str::from_utf8(payload).ok()?;
            let mut fields = text.splitn(4, ' ');
            let kind = SentinelKind::parse(fields.next()?)?;
            let generation = fields.next()?.parse().ok()?;
            let kept = fields.next()?;
            let name = fields.next()?;
            if name.is_empty() {
                return None;
            }
            Some(Record::Sentinel(Sentinel {
                kind,
                name: name.to_owned(),
                generation,
                kept_since: (kept != "-").then(|| kept.to_owned()),
            }))
        }
        _ => None,
    }
}

fn name_of(path: &Path) -> io::Result<String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a pending file name", path.display()),
            )
        })
}

/// The lock appenders share and a drainer takes alone, beside the pending file.
fn open_lock(path: &Path) -> io::Result<File> {
    let lock = path.with_file_name(format!("{}.lock", name_of(path)?));
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock)
}

/// Appends records to a pending file in one write, creating the file if needed. Waits for a
/// drainer's rename, which is only ever a rename. Not flushed: a record must survive a kill,
/// which the page cache gives, and power loss is caught separately (a cursor or generation
/// from an earlier boot is never trusted).
pub fn append(path: &Path, records: &[Record]) -> io::Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let lock = open_lock(path)?;
    lock.lock_shared()?;
    write_records(path, records)?;
    lock.unlock()
}

/// [`append`] that waits at most `wait` for the shared lock (a hook's budget). `false` when a
/// drainer held it all that time: the caller marks the Layer dirty instead.
pub fn append_within(path: &Path, records: &[Record], wait: Duration) -> io::Result<bool> {
    if records.is_empty() {
        return Ok(true);
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let lock = open_lock(path)?;
    let deadline = Instant::now() + wait;
    loop {
        match lock.try_lock_shared() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => {
                let now = Instant::now();
                if now >= deadline {
                    return Ok(false);
                }
                std::thread::sleep((deadline - now).min(Duration::from_micros(200)));
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
    write_records(path, records)?;
    lock.unlock()?;
    Ok(true)
}

fn write_records(path: &Path, records: &[Record]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .read(true)
        .open(path)?;
    let mut bytes = Vec::with_capacity(records.len() * 64);
    if ends_torn(&mut file)? {
        bytes.push(b'\n');
    }
    for record in records {
        encode(record, &mut bytes)?;
    }
    file.write_all(&bytes)
}

fn ends_torn(file: &mut File) -> io::Result<bool> {
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(false);
    }
    let mut last = [0u8; 1];
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_exact_at(&mut last, len - 1)?;
    }
    #[cfg(not(unix))]
    {
        file.seek(SeekFrom::Start(len - 1))?;
        file.read_exact(&mut last)?;
    }
    Ok(last[0] != b'\n')
}

/// Every complete record from byte `offset` on, and the offset just past the last complete
/// line. A missing file reads as empty. Lines that are not records (a torn line that a later
/// appender ended) are skipped.
pub fn read_from(path: &Path, offset: u64) -> io::Result<(Vec<Record>, u64)> {
    let (records, end) = read_from_with_ends(path, offset)?;
    Ok((records.into_iter().map(|(record, _)| record).collect(), end))
}

/// Like [read_from], with each record's end offset: where a reader that stops after it
/// resumes.
pub fn read_from_with_ends(path: &Path, offset: u64) -> io::Result<(Vec<(Record, u64)>, u64)> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), offset)),
        Err(error) => return Err(error),
    };
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let mut records = Vec::new();
    let mut start = 0;
    while let Some(len) = bytes[start..].iter().position(|&b| b == b'\n') {
        let end = start + len + 1;
        if let Some(record) = decode(&bytes[start..start + len]) {
            records.push((record, offset + end as u64));
        }
        start = end;
    }
    Ok((records, offset + start as u64))
}

/// Every complete record in a pending file.
pub fn read(path: &Path) -> io::Result<Vec<Record>> {
    read_from(path, 0).map(|(records, _)| records)
}

/// Records taken from a pending file by [`drain`].
#[derive(Debug)]
pub struct Drained {
    pub records: Vec<Record>,
    files: Vec<PathBuf>,
}

impl Drained {
    /// The records are saved: forget them.
    pub fn done(self) -> io::Result<()> {
        for file in self.files {
            match fs::remove_file(&file) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

/// Takes every record in the pending file at `path`: renames it aside under the exclusive
/// lock, so appenders carry on into a fresh file. With `sweep`, files a killed drainer left
/// aside are taken too. Only the save-lock holder drains, so no other drainer's files are
/// swept. Call [`Drained::done`] once the records are saved.
pub fn drain(path: &Path, sweep: bool) -> io::Result<Drained> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = name_of(path)?;
    let prefix = format!("{name}.drain.");
    let aside = path.with_file_name(format!(
        "{prefix}{}.{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let lock = open_lock(path)?;
    lock.lock()?;
    let renamed = match fs::rename(path, &aside) {
        Ok(()) => true,
        Err(error) if error.kind() == ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    lock.unlock()?;
    let mut files = Vec::new();
    if sweep {
        let dir = path.parent().filter(|p| !p.as_os_str().is_empty());
        for entry in fs::read_dir(dir.unwrap_or(Path::new(".")))? {
            let entry = entry?;
            let leftover: OsString = entry.file_name();
            if leftover.to_str().is_some_and(|n| n.starts_with(&prefix)) && entry.path() != aside {
                files.push(entry.path());
            }
        }
        files.sort();
    }
    if renamed {
        files.push(aside);
    }
    let mut records = Vec::new();
    for file in &files {
        records.extend(read(file)?);
    }
    Ok(Drained { records, files })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<Record> {
        vec![
            Record::Path(PathBuf::from("/l/a b.txt")),
            Record::Path(PathBuf::from("/l/new\nline\\slash")),
            Record::Rescan(PathBuf::from("/l/moved")),
            Record::Hash(PathBuf::from("/l/db.sqlite")),
            Record::Unbounded("events dropped".into()),
            Record::Sentinel(Sentinel {
                kind: SentinelKind::Close,
                name: "sentinel.close.1.2".into(),
                generation: 7,
                kept_since: Some("sentinel.open.1.1".into()),
            }),
            Record::Sentinel(Sentinel {
                kind: SentinelKind::Open,
                name: "sentinel.open.1.1".into(),
                generation: 7,
                kept_since: None,
            }),
        ]
    }

    #[test]
    fn records_round_trip_through_a_file_including_awkward_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending");
        let records = sample();
        append(&path, &records[..3]).unwrap();
        append(&path, &records[3..]).unwrap();
        assert_eq!(read(&path).unwrap(), records);
    }

    #[test]
    fn a_torn_tail_is_skipped_and_never_swallows_the_next_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending");
        append(&path, &[Record::Path("/l/a".into())]).unwrap();
        // A writer killed mid-record.
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"p /l/tor")
            .unwrap();
        let (records, offset) = read_from(&path, 0).unwrap();
        assert_eq!(records, [Record::Path("/l/a".into())]);
        append(&path, &[Record::Path("/l/b".into())]).unwrap();
        let (rest, _) = read_from(&path, offset).unwrap();
        assert_eq!(
            rest,
            [Record::Path("/l/tor".into()), Record::Path("/l/b".into())]
        );
    }

    #[test]
    fn reading_from_an_offset_returns_only_later_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending");
        assert_eq!(read_from(&path, 0).unwrap(), (vec![], 0));
        append(&path, &[Record::Path("/l/a".into())]).unwrap();
        let (_, offset) = read_from(&path, 0).unwrap();
        append(&path, &[Record::Hash("/l/b".into())]).unwrap();
        assert_eq!(
            read_from(&path, offset).unwrap().0,
            [Record::Hash("/l/b".into())]
        );
    }

    #[test]
    fn malformed_lines_are_not_records() {
        for line in [
            &b""[..],
            b"p",
            b"pX",
            b"x /a",
            b"p /bad\\q",
            b"s open x - n",
            b"s nope 1 - n",
        ] {
            assert_eq!(decode(line), None, "{:?}", String::from_utf8_lossy(line));
        }
        assert!(
            encode(
                &Record::Sentinel(Sentinel {
                    kind: SentinelKind::Open,
                    name: "has space".into(),
                    generation: 1,
                    kept_since: None
                }),
                &mut Vec::new()
            )
            .is_err()
        );
    }

    #[test]
    fn a_drain_takes_everything_once_and_a_killed_drainer_loses_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PENDING);
        append(&path, &[Record::Path("/l/a".into())]).unwrap();
        let first = drain(&path, true).unwrap();
        assert_eq!(first.records, [Record::Path("/l/a".into())]);
        // No done(): the drainer died before saving. An append lands in a fresh file.
        drop(first);
        assert!(append_within(&path, &[Record::Hash("/l/b".into())], Duration::ZERO).unwrap());
        let second = drain(&path, true).unwrap();
        assert_eq!(
            second.records,
            [Record::Path("/l/a".into()), Record::Hash("/l/b".into())]
        );
        second.done().unwrap();
        assert!(drain(&path, true).unwrap().records.is_empty());
    }

    #[test]
    fn an_appender_during_a_drain_loses_no_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PENDING);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = {
            let (path, stop) = (path.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut n = 0;
                while !stop.load(Ordering::Relaxed) || n < 500 {
                    append(&path, &[Record::Path(format!("/l/{n}").into())]).unwrap();
                    n += 1;
                }
                n
            })
        };
        let mut got = std::collections::HashSet::new();
        for _ in 0..50 {
            let drained = drain(&path, true).unwrap();
            got.extend(drained.records.clone());
            drained.done().unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        let written = writer.join().unwrap();
        got.extend(drain(&path, true).unwrap().records);
        assert_eq!(got.len(), written);
    }

    #[test]
    fn concurrent_appenders_never_interleave_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending");
        let writers: Vec<_> = (0..4)
            .map(|w| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for i in 0..250 {
                        let batch: Vec<_> = (0..4)
                            .map(|j| Record::Path(format!("/l/{w}/{i}/{j}").into()))
                            .collect();
                        append(&path, &batch).unwrap();
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let records = read(&path).unwrap();
        assert_eq!(records.len(), 4 * 250 * 4);
        let unique: std::collections::HashSet<_> = records.into_iter().collect();
        assert_eq!(unique.len(), 4000);
    }
}
