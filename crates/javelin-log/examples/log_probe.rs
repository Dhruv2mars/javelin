//! Measures the local save log for the proof gate (vcs.md section 13). Run through
//! `tools/vcs-probes/log.sh` (release mode). Each line is `name key=value ...`.
//!
//! An optional argument names the folder to measure in (default: a temporary folder), so the
//! numbers can be taken on the volume the Layers live on.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use javelin_log::{Append, Data, Log, LogReader, NewChunk, NewSave, StateHash, set_uploaded};
use javelin_model::{ContentId, Mode, Position, RepoPath};

fn bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(len);
    out
}

fn fresh(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn save(log: &mut Log, path: &RepoPath, data: &[u8], id: ContentId) -> Position {
    log.append(Append::Save(NewSave {
        path,
        mode: Mode::File,
        content: id,
        data: Data::Inline(data),
    }))
    .unwrap()
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn percentile(sorted: &[Duration], p: f64) -> f64 {
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    ms(sorted[i])
}

fn appends(root: &Path, size: usize, count: usize) {
    let dir = fresh(root, &format!("append-{size}"));
    let (mut log, _) = Log::open(&dir).unwrap();
    // Distinct contents, hashed up front as capture would have hashed them.
    let mut data = bytes(size as u64, size);
    let paths: Vec<RepoPath> = (0..64)
        .map(|i| RepoPath::parse(&format!("src/f{i}.rs")).unwrap())
        .collect();
    let mut ids = Vec::with_capacity(count);
    let mut contents = Vec::with_capacity(count.min(4096));
    for i in 0..count.min(4096) {
        data[..8].copy_from_slice(&(i as u64).to_le_bytes());
        contents.push(data.clone());
        ids.push(ContentId::of(&data));
    }
    let started = Instant::now();
    for i in 0..count {
        let k = i % contents.len();
        save(&mut log, &paths[i % paths.len()], &contents[k], ids[k]);
    }
    let elapsed = started.elapsed();
    println!(
        "log_append size={size} count={count} appends_per_s={:.0} mb_per_s={:.1} us_per_append={:.1}",
        count as f64 / elapsed.as_secs_f64(),
        (count * size) as f64 / elapsed.as_secs_f64() / 1e6,
        elapsed.as_secs_f64() * 1e6 / count as f64
    );
}

fn large(root: &Path, files: usize, file_mib: usize) {
    let dir = fresh(root, "large");
    let (mut log, _) = Log::open(&dir).unwrap();
    let chunk = 1 << 20;
    let mut total = 0;
    let mut elapsed = Duration::ZERO;
    for f in 0..files {
        let chunks: Vec<Vec<u8>> = (0..file_mib)
            .map(|c| bytes((f * 1000 + c) as u64, chunk))
            .collect();
        let ids: Vec<ContentId> = chunks.iter().map(|c| ContentId::of(c)).collect();
        let whole = ContentId::of(&chunks.concat());
        let new: Vec<NewChunk<'_>> = chunks
            .iter()
            .zip(&ids)
            .map(|(bytes, id)| NewChunk {
                id: *id,
                len: bytes.len() as u32,
                bytes: Some(bytes),
            })
            .collect();
        let path = RepoPath::parse(&format!("assets/big{f}.bin")).unwrap();
        let started = Instant::now();
        log.append(Append::Save(NewSave {
            path: &path,
            mode: Mode::File,
            content: whole,
            data: Data::Chunks(&new),
        }))
        .unwrap();
        elapsed += started.elapsed();
        total += file_mib * chunk;
    }
    let started = Instant::now();
    log.checkpoint(true, StateHash::default()).unwrap();
    let flush = started.elapsed();
    println!(
        "log_large_save files={files} file_mib={file_mib} mb_per_s={:.0} then_checkpoint_ms={:.1}",
        total as f64 / elapsed.as_secs_f64() / 1e6,
        ms(flush)
    );
}

fn checkpoints(root: &Path, rounds: usize) {
    let dir = fresh(root, "checkpoint");
    let (mut log, _) = Log::open(&dir).unwrap();
    let path = RepoPath::parse("src/lib.rs").unwrap();
    let mut times = Vec::with_capacity(rounds);
    for i in 0..rounds {
        for j in 0..5 {
            let data = bytes((i * 5 + j) as u64, 1024);
            save(&mut log, &path, &data, ContentId::of(&data));
        }
        let started = Instant::now();
        log.checkpoint(true, StateHash::default()).unwrap();
        times.push(started.elapsed());
    }
    times.sort();
    println!(
        "log_checkpoint count={rounds} p50_ms={:.2} p95_ms={:.2} p99_ms={:.2} max_ms={:.2}",
        percentile(&times, 0.50),
        percentile(&times, 0.95),
        percentile(&times, 0.99),
        ms(*times.last().unwrap())
    );
}

fn open_and_replay(root: &Path, records: u64) {
    let dir = fresh(root, "replay");
    let (mut log, _) = Log::open(&dir).unwrap();
    let paths: Vec<RepoPath> = (0..500)
        .map(|i| RepoPath::parse(&format!("pkg/m{i}/index.ts")).unwrap())
        .collect();
    let mut written = 0;
    while written < records {
        if written % 1000 == 999 {
            log.checkpoint(true, StateHash::default()).unwrap();
        } else {
            let data = bytes(written, 200);
            save(
                &mut log,
                &paths[written as usize % paths.len()],
                &data,
                ContentId::of(&data),
            );
        }
        written += 1;
    }
    // Saves after the last checkpoint, as a live Layer has.
    for i in 0..300 {
        let data = bytes(records + i, 200);
        save(&mut log, &paths[i as usize], &data, ContentId::of(&data));
    }
    let bytes_on_disk = log.disk_bytes().unwrap();
    drop(log);

    let started = Instant::now();
    let (log, _) = Log::open(&dir).unwrap();
    let writer_open = started.elapsed();
    drop(log);
    let started = Instant::now();
    let mut reader = LogReader::open(&dir).unwrap();
    let reader_open = started.elapsed();
    let started = Instant::now();
    let status = javelin_log::positions(&dir).unwrap();
    let status_time = started.elapsed();
    let started = Instant::now();
    let state = reader.state().unwrap();
    let replay = started.elapsed();
    std::fs::remove_file(dir.join("tail.hint")).unwrap();
    let started = Instant::now();
    let (log, _) = Log::open(&dir).unwrap();
    let no_hint = started.elapsed();
    assert_eq!(log.saved(), status.saved);
    println!(
        "log_open records={} segments={} mb={:.1} writer_open_ms={:.2} reader_open_ms={:.2} status_ms={:.2} writer_open_no_hint_ms={:.2} replay_ms={:.1} paths={}",
        status.saved,
        std::fs::read_dir(&dir)
            .unwrap()
            .filter(|e| e
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("seg-"))
            .count(),
        bytes_on_disk as f64 / 1e6,
        ms(writer_open),
        ms(reader_open),
        ms(status_time),
        ms(no_hint),
        ms(replay),
        state.paths.len()
    );
}

fn reclaim(root: &Path, edits: u64, size: usize) {
    let dir = fresh(root, "reclaim");
    let (mut log, _) = Log::open(&dir).unwrap();
    let path = RepoPath::parse("assets/model.bin").unwrap();
    let mut data = bytes(1, size);
    for i in 0..edits {
        data[..8].copy_from_slice(&i.to_le_bytes());
        save(&mut log, &path, &data, ContentId::of(&data));
        if i % 100 == 99 {
            log.checkpoint(true, StateHash::default()).unwrap();
        }
    }
    set_uploaded(&dir, log.saved()).unwrap();
    let started = Instant::now();
    let report = log.reclaim(&[]).unwrap();
    let elapsed = started.elapsed();
    println!(
        "log_reclaim edits={edits} size={size} ms={:.0} bytes_before={} bytes_after={} bytes_freed={} saves_reclaimed={} segments_rewritten={}",
        ms(elapsed),
        report.bytes_before,
        report.bytes_after,
        report.bytes_freed(),
        report.saves_reclaimed,
        report.segments_rewritten
    );
}

fn raw_flush(root: &Path, rounds: usize) {
    use std::io::Write;
    let dir = fresh(root, "flush");
    std::fs::create_dir_all(&dir).unwrap();
    let mut file = std::fs::File::create(dir.join("f")).unwrap();
    let mut times = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        file.write_all(&[7; 4096]).unwrap();
        let started = Instant::now();
        javelin_os::full_flush(&file).unwrap();
        times.push(started.elapsed());
    }
    times.sort();
    println!(
        "os_full_flush bytes=4096 count={rounds} p50_ms={:.2} p95_ms={:.2} p99_ms={:.2}",
        percentile(&times, 0.50),
        percentile(&times, 0.95),
        percentile(&times, 0.99)
    );
}

fn main() {
    let temp;
    let root = match std::env::args_os().nth(1) {
        Some(dir) => PathBuf::from(dir),
        None => {
            temp = tempfile::tempdir().unwrap();
            temp.path().to_owned()
        }
    };
    std::fs::create_dir_all(&root).unwrap();
    raw_flush(&root, 200);
    appends(&root, 1024, 50_000);
    appends(&root, 64 << 10, 4_000);
    large(&root, 4, 64);
    checkpoints(&root, 200);
    open_and_replay(&root, 100_000);
    reclaim(&root, 1000, 100 << 10);
}
