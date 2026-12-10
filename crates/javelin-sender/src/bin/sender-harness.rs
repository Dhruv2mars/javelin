//! The sender and `javelin sync` as real processes, for the process tests and the probe. Every
//! file is under one root folder:
//!
//!     ROOT/queue, ROOT/unsendable     the queue folder and its sibling
//!     ROOT/sender.lock, ROOT/wake.sock, ROOT/heartbeat, ROOT/limits.json
//!     ROOT/logs                       the folder-backed fake save log
//!     ROOT/node                       the folder-backed mock node (unless --memory-node)
//!     ROOT/events.log                 one line per start attempt: spawned, won or lost
//!
//! Usage:
//!     sender-harness run ROOT [--window-ms N] [--idle-ms N] [--retry-job] [--memory-node]
//!     sender-harness start ROOT [the same flags]
//!     sender-harness sync ROOT (--os-job [--max-rounds N] | --interactive)

use std::{
    ffi::OsString,
    fs::OpenOptions,
    io::{self, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use javelin_model::{ContentId, DeviceId};
use javelin_sender::{
    Interactive, Job, JobContext, Launch, Node, OneNode, Parts, RunEnd, SenderPaths, Settings,
    StartReason, SystemClock, ensure_running, fake::FolderLogs, mock::MockNode, run_sender,
    sync_interactive, sync_os_job,
};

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

/// One device per root, the same in every process that opens it.
fn device(root: &Path) -> DeviceId {
    let hash = ContentId::of(root.as_os_str().as_encoded_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash.as_bytes()[..16]);
    DeviceId::from_bytes(bytes)
}

fn event(root: &Path, line: &str) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("events.log"))?;
    file.write_all(format!("{line}\n").as_bytes())
}

/// Writes "won" the first time the loop asks it, which only the sender holding the lock does.
struct Won {
    root: PathBuf,
    told: bool,
}

impl Job for Won {
    fn name(&self) -> &str {
        "won"
    }

    fn has_work(&mut self, _context: &JobContext<'_>) -> io::Result<bool> {
        if !self.told {
            self.told = true;
            event(&self.root, &format!("won {}", std::process::id()))?;
        }
        Ok(false)
    }
}

struct Flags {
    settings: Settings,
    memory_node: bool,
    passed: Vec<OsString>,
}

fn flags(args: &[String]) -> Result<Flags, String> {
    let mut settings = Settings::default();
    let mut memory_node = false;
    let mut passed = Vec::new();
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        passed.push(flag.into());
        let mut millis = || -> Result<Duration, String> {
            let value = args.next().ok_or(format!("{flag} needs a value"))?;
            passed.push(value.into());
            value
                .parse()
                .map(Duration::from_millis)
                .map_err(|_| format!("{flag} takes milliseconds"))
        };
        match flag.as_str() {
            "--window-ms" => settings.window = millis()?,
            "--idle-ms" => settings.idle_exit = millis()?,
            "--retry-job" => settings.retry_job_installed = true,
            "--memory-node" => memory_node = true,
            other => return Err(format!("unknown flag {other}")),
        }
    }
    Ok(Flags {
        settings,
        memory_node,
        passed,
    })
}

fn parts(root: &Path, memory_node: bool) -> io::Result<Parts> {
    let node: Arc<dyn Node> = if memory_node {
        Arc::new(MockNode::in_memory())
    } else {
        Arc::new(MockNode::in_folder(root.join("node"))?)
    };
    Ok(Parts {
        paths: paths(root),
        logs: Arc::new(FolderLogs::new(root.join("logs"))?),
        nodes: Arc::new(OneNode::new("repo", node)),
        device: device(root),
        clock: Arc::new(SystemClock::new()),
    })
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("sender-harness: {error}");
            ExitCode::from(64)
        }
    }
}

fn run(args: &[String]) -> Result<ExitCode, String> {
    let (Some(command), Some(root)) = (args.first(), args.get(1)) else {
        return Err("usage: sender-harness (run|start|sync) ROOT [flags]".into());
    };
    let root = PathBuf::from(root);
    let rest = &args[2..];
    let io = |error: io::Error| error.to_string();
    match command.as_str() {
        "run" => {
            let flags = flags(rest)?;
            let jobs: Vec<Box<dyn Job>> = vec![Box::new(Won {
                root: root.clone(),
                told: false,
            })];
            match run_sender(
                parts(&root, flags.memory_node).map_err(io)?,
                flags.settings,
                jobs,
            )
            .map_err(io)?
            {
                RunEnd::Exited => Ok(ExitCode::SUCCESS),
                RunEnd::AlreadyRunning => {
                    event(&root, &format!("lost {}", std::process::id())).map_err(io)?;
                    Ok(ExitCode::SUCCESS)
                }
            }
        }
        "start" => {
            let flags = flags(rest)?;
            let program = std::env::current_exe().map_err(io)?;
            let mut launch_args: Vec<OsString> = vec!["run".into(), root.clone().into()];
            launch_args.extend(flags.passed);
            let launch = Launch {
                program,
                args: launch_args,
            };
            let ensured =
                ensure_running(&paths(&root), &launch, StartReason::FirstSave).map_err(io)?;
            match ensured {
                javelin_sender::Ensured::Started { pid }
                | javelin_sender::Ensured::Restarted { pid, .. } => {
                    event(&root, &format!("spawned {pid}")).map_err(io)?;
                    println!("spawned {pid}");
                }
                javelin_sender::Ensured::Running => println!("running"),
            }
            Ok(ExitCode::SUCCESS)
        }
        "sync" => {
            let parts = parts(&root, false).map_err(io)?;
            let settings = Settings::default();
            match rest.first().map(String::as_str) {
                Some("--os-job") => {
                    let max_rounds = match rest.get(1).map(String::as_str) {
                        Some("--max-rounds") => Some(
                            rest.get(2)
                                .and_then(|n| n.parse().ok())
                                .ok_or("--max-rounds takes a count")?,
                        ),
                        _ => None,
                    };
                    let status = sync_os_job(&parts, &settings, max_rounds).map_err(io)?;
                    Ok(ExitCode::from(status.clamp(0, 255) as u8))
                }
                Some("--interactive") => match sync_interactive(&parts, &settings).map_err(io)? {
                    Interactive::Done { layers, publishes } => {
                        println!("done layers={layers} publishes={publishes}");
                        Ok(ExitCode::SUCCESS)
                    }
                    Interactive::Offline { remaining } => {
                        println!("offline remaining={remaining}");
                        Ok(ExitCode::from(2))
                    }
                },
                _ => Err("sync takes --os-job or --interactive".into()),
            }
        }
        other => Err(format!("unknown command {other}")),
    }
}
