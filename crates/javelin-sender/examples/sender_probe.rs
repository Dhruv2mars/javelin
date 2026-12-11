//! Measures what the spec's proof gate (vcs.md section 13) asks of the sender, against the
//! mock node, printing `name key=value ...` lines. Run by tools/vcs-probes/sender.sh in release
//! mode.
//!
//!     sender_probe --harness PATH [--layers N] [--seconds N] [--launchd] [--systemd]
//!
//! - start: time from `ensure_running` to a live sender (the lock held and marked).
//! - latency: save-to-acknowledged p50/p95 with the real 2 s window.
//! - load: the sender's CPU seconds and peak resident memory while N Layers each append a
//!   save per second (100 Layers, 60 s by default). The node is the in-memory mock inside the
//!   sender process, so its hashing counts against the sender.
//! - launchd (macOS, off by default): installs the agent under a probe label with a temporary
//!   queue folder, drops an item and reports whether launchd ran the command; removes it all.
//! - systemd (Linux, off by default): the same with the user path unit, plus whether it ran
//!   again once the queue was empty (it must not spin) and whether the user lingers.

use std::{
    collections::VecDeque,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use javelin_model::{LayerId, Position};
use javelin_os::FileLock;
use javelin_sender::{
    Launch, LayerLogs, QueueFolder, SenderPaths, StartReason, ensure_running,
    fake::{FolderLogs, Record},
    os_job::{JobCommand, SystemdJob},
};

#[cfg(unix)]
use javelin_sender::os_job::LaunchdAgent;

fn paths(root: &Path) -> SenderPaths {
    SenderPaths {
        queue: root.join("queue"),
        unsendable: root.join("unsendable"),
        lock: root.join("sender.lock"),
        wake: root.join("wake.sock"),
        limits: root.join("limits.json"),
        heartbeat: root.join("heartbeat"),
    }
}

fn percentile(sorted: &[Duration], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let index = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[index].as_secs_f64() * 1000.0
}

fn wait_until(limit: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    false
}

fn probe_start(harness: &Path) {
    let mut times = Vec::new();
    for _ in 0..20 {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let paths = paths(&root);
        let launch = Launch {
            program: harness.into(),
            args: vec![
                "run".into(),
                root.clone().into(),
                "--idle-ms".into(),
                "200".into(),
                "--memory-node".into(),
            ],
        };
        let started = Instant::now();
        ensure_running(&paths, &launch, StartReason::FirstSave).unwrap();
        // Alive once it holds the lock and has written itself into it.
        let alive = wait_until(Duration::from_secs(10), || {
            fs::metadata(&paths.lock).is_ok_and(|meta| meta.len() > 0)
        });
        assert!(alive, "the sender never started");
        times.push(started.elapsed());
        wait_until(Duration::from_secs(10), || {
            !FileLock::is_held(&paths.lock).unwrap_or(true)
        });
    }
    times.sort();
    println!(
        "sender_start trials={} p50_ms={:.1} p95_ms={:.1} max_ms={:.1}",
        times.len(),
        percentile(&times, 0.5),
        percentile(&times, 0.95),
        times.last().unwrap().as_secs_f64() * 1000.0
    );
}

/// CPU seconds and resident kilobytes of a process, read from `ps`.
fn usage(pid: u32) -> Option<(f64, u64)> {
    let output = Command::new("ps")
        .args(["-o", "time=,rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut fields = text.split_whitespace();
    let time = fields.next()?;
    let rss = fields.next()?.parse().ok()?;
    // "M:SS.ss" on macOS, "[DD-]HH:MM:SS" on Linux.
    let seconds = time
        .rsplit(['-'])
        .next()?
        .split(':')
        .try_fold(0.0, |total, part| {
            part.parse::<f64>().ok().map(|v| total * 60.0 + v)
        })?;
    Some((cpu_seconds(pid).unwrap_or(seconds), rss))
}

/// Linux's `ps` rounds CPU time to whole seconds; /proc has clock ticks.
#[cfg(target_os = "linux")]
fn cpu_seconds(pid: u32) -> Option<f64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<&str> = stat[stat.rfind(')')? + 2..].split_whitespace().collect();
    let ticks: f64 = fields.get(11)?.parse::<f64>().ok()? + fields.get(12)?.parse::<f64>().ok()?;
    let hz: f64 = String::from_utf8(Command::new("getconf").arg("CLK_TCK").output().ok()?.stdout)
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(ticks / hz)
}

#[cfg(not(target_os = "linux"))]
fn cpu_seconds(_pid: u32) -> Option<f64> {
    None
}

fn probe_load(harness: &Path, layers: usize, seconds: u64) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let paths = paths(&root);
    let queue = QueueFolder::new(&paths.queue, &paths.unsendable);
    let logs = Arc::new(FolderLogs::new(root.join("logs")).unwrap());
    let ids: Vec<LayerId> = (0..layers)
        .map(|_| {
            let id = LayerId::generate().unwrap();
            logs.create(id).unwrap();
            id
        })
        .collect();
    let mut sender = Command::new(harness)
        .arg("run")
        .arg(&root)
        .arg("--memory-node")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    assert!(wait_until(Duration::from_secs(10), || fs::metadata(
        &paths.lock
    )
    .is_ok_and(|m| m.len() > 0)));
    let begin = Instant::now();
    let mut pending: Vec<VecDeque<(Position, Instant)>> = vec![VecDeque::new(); layers];
    let mut latencies = Vec::new();
    let mut next_save = vec![Duration::ZERO; layers];
    for (i, due) in next_save.iter_mut().enumerate() {
        *due = Duration::from_millis((i as u64 * 1000) / layers as u64);
    }
    let mut peak_rss = 0;
    let mut last_sample = Instant::now();
    let total = Duration::from_secs(seconds);
    let mut payload = 0u64;
    while begin.elapsed() < total + Duration::from_secs(5) {
        let now = begin.elapsed();
        // A sender that dies mid-run would make every later latency meaningless.
        if let Some(status) = sender.try_wait().unwrap() {
            panic!("the sender exited during the load run: {status}");
        }
        if now < total {
            for (i, due) in next_save.iter_mut().enumerate() {
                if *due <= now {
                    payload += 1;
                    let text = format!("save {payload} of layer {i}: some edited source text");
                    let frame = logs
                        .save(&queue, ids[i], &Record::save(text.as_bytes()))
                        .unwrap();
                    pending[i].push_back((frame.position, Instant::now()));
                    *due += Duration::from_secs(1);
                }
            }
        }
        for (i, waiting) in pending.iter_mut().enumerate() {
            if waiting.is_empty() {
                continue;
            }
            let acked = logs.positions(ids[i]).unwrap().unwrap().acknowledged;
            while waiting
                .front()
                .is_some_and(|(position, _)| *position <= acked)
            {
                let (_, saved) = waiting.pop_front().unwrap();
                latencies.push(saved.elapsed());
            }
        }
        if last_sample.elapsed() >= Duration::from_secs(1) {
            if let Some((_, rss)) = usage(sender.id()) {
                peak_rss = peak_rss.max(rss);
            }
            last_sample = Instant::now();
        }
        if now >= total && pending.iter().all(VecDeque::is_empty) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let (cpu, rss) = usage(sender.id()).unwrap_or((f64::NAN, 0));
    peak_rss = peak_rss.max(rss);
    sender.kill().unwrap();
    sender.wait().unwrap();
    let unacked: usize = pending.iter().map(VecDeque::len).sum();
    latencies.sort();
    println!(
        "sender_latency samples={} unacked={} p50_ms={:.0} p95_ms={:.0} max_ms={:.0}",
        latencies.len(),
        unacked,
        percentile(&latencies, 0.5),
        percentile(&latencies, 0.95),
        latencies
            .last()
            .map_or(f64::NAN, |d| d.as_secs_f64() * 1000.0)
    );
    println!(
        "sender_load layers={layers} seconds={seconds} saves={payload} cpu_s={cpu:.2} cpu_pct_of_core={:.2} rss_peak_kb={peak_rss}",
        cpu / seconds as f64 * 100.0
    );
}

/// A command for the OS to run: note the run, then empty the queue folder.
fn marker_command(marker: &Path, queue: &Path) -> JobCommand {
    JobCommand {
        program: PathBuf::from("/bin/sh"),
        args: vec![
            "-c".into(),
            format!(
                "date +%s >> '{}'; rm -f '{}'/*",
                marker.display(),
                queue.display()
            ),
        ],
    }
}

fn runs(marker: &Path) -> usize {
    fs::read_to_string(marker).map_or(0, |text| text.lines().count())
}

#[cfg(unix)]
fn probe_launchd() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let queue = root.join("queue");
    fs::create_dir_all(&queue).unwrap();
    let marker = root.join("runs");
    let agent = LaunchdAgent {
        label: format!("codes.javelin.probe.{}", std::process::id()),
        command: marker_command(&marker, &queue),
        queue: queue.clone(),
        log: None,
    };
    let folder = root.join("agents");
    agent.install(&folder).unwrap();
    let loaded = agent.load(&folder);
    let mut line = format!("sender_launchd loaded={}", loaded.is_ok());
    if loaded.is_ok() {
        // RunAtLoad runs it once at load with the queue empty; ThrottleInterval may then hold
        // the next run up to 60 s.
        let at_load = wait_until(Duration::from_secs(10), || runs(&marker) >= 1);
        let before = runs(&marker);
        let dropped = Instant::now();
        fs::write(queue.join("layer-probe"), b"").unwrap();
        let ran = wait_until(Duration::from_secs(90), || runs(&marker) > before);
        let latency = dropped.elapsed().as_secs_f64();
        // The command removes the item after it writes the marker, so wait for that too.
        let emptied = wait_until(Duration::from_secs(10), || {
            fs::read_dir(&queue).is_ok_and(|mut d| d.next().is_none())
        });
        // Empty queue: launchd must not run it again.
        let settled = runs(&marker);
        std::thread::sleep(Duration::from_secs(70));
        let spun = runs(&marker) > settled;
        line += &format!(
            " ran_at_load={at_load} ran_on_item={ran} seconds_to_run={latency:.1} queue_emptied={emptied} ran_again_when_empty={spun}"
        );
        let _ = agent.unload();
    }
    agent.uninstall(&folder).unwrap();
    println!("{line}");
}

fn probe_systemd() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let queue = root.join("queue");
    fs::create_dir_all(&queue).unwrap();
    let marker = root.join("runs");
    let job = SystemdJob {
        name: format!("javelin-probe-{}", std::process::id()),
        command: marker_command(&marker, &queue),
        queue: queue.clone(),
    };
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| OsString::from("/root")));
    let folder = home.join(".config/systemd/user");
    let user = std::env::var("USER").unwrap_or_default();
    let lingering = javelin_sender::os_job::lingering(Path::new("/var/lib/systemd/linger"), &user);
    let booted = javelin_sender::os_job::systemd_booted(Path::new("/run"));
    job.install(&folder).unwrap();
    let enabled = job.enable();
    let mut line = format!(
        "sender_systemd booted={booted} lingering={lingering} enabled={}",
        enabled.is_ok()
    );
    if let Err(error) = &enabled {
        line += &format!(" error={:?}", error.to_string());
    } else {
        // Enabling the service runs it once (the login run) with the queue empty.
        wait_until(Duration::from_secs(10), || runs(&marker) >= 1);
        let before = runs(&marker);
        let dropped = Instant::now();
        fs::write(queue.join("layer-probe"), b"").unwrap();
        let ran = wait_until(Duration::from_secs(90), || runs(&marker) > before);
        let latency = dropped.elapsed().as_secs_f64();
        let settled = runs(&marker);
        std::thread::sleep(Duration::from_secs(70));
        let spun = runs(&marker) > settled;
        line +=
            &format!(" ran_on_item={ran} seconds_to_run={latency:.1} ran_again_when_empty={spun}");
        let _ = job.disable();
    }
    job.uninstall(&folder).unwrap();
    let _ = Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status();
    println!("{line}");
}

fn main() {
    let mut harness = None;
    let mut layers = 100;
    let mut seconds = 60;
    let (mut launchd, mut systemd) = (false, false);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--harness" => harness = args.next().map(PathBuf::from),
            "--layers" => {
                layers = args
                    .next()
                    .and_then(|n| n.parse().ok())
                    .expect("--layers N")
            }
            "--seconds" => {
                seconds = args
                    .next()
                    .and_then(|n| n.parse().ok())
                    .expect("--seconds N")
            }
            "--launchd" => launchd = true,
            "--systemd" => systemd = true,
            other => panic!("unknown argument {other}"),
        }
    }
    let harness = harness.expect("--harness PATH to the sender-harness binary");
    probe_start(&harness);
    probe_load(&harness, layers, seconds);
    #[cfg(unix)]
    if launchd {
        probe_launchd();
    }
    #[cfg(not(unix))]
    let _ = launchd;
    if systemd {
        probe_systemd();
    }
}
