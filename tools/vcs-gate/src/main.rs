//! vcs-gate: runs the proof-gate probes and checks their lines against the section 13 table.
//!
//!     vcs-gate [--dir FOLDER] [--probe NAME]... [--json] [--fail-not-measured]
//!              [--save DIR] [--from DIR] [--platform macos|linux] [--probes-dir DIR]
//!
//! --dir is the folder (volume) to measure, passed to every probe that takes one. --probe picks
//! probes (repeat or comma-separate; default all). --save keeps each probe's standard output as
//! DIR/NAME.out (and the failure as NAME.err) with report.json; --from judges such a folder
//! instead of running anything. Exit: 0 no gate missed, 1 a gate missed (or, with
//! --fail-not-measured, was not measured), 2 a probe failed to run or its output was unreadable.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    time::Instant,
};

use javelin_vcs_gate::{Folder, PROBES, Platform, Probe, ProbeRun, ProbeStatus, Report};

struct Args {
    dir: Option<PathBuf>,
    probes: Vec<String>,
    json: bool,
    fail_not_measured: bool,
    save: Option<PathBuf>,
    from: Option<PathBuf>,
    platform: Option<Platform>,
    probes_dir: PathBuf,
}

const USAGE: &str = "usage: vcs-gate [--dir FOLDER] [--probe NAME]... [--json] [--fail-not-measured] [--save DIR] [--from DIR] [--platform macos|linux] [--probes-dir DIR]";

fn args() -> Result<Args, String> {
    let mut args = Args {
        dir: None,
        probes: Vec::new(),
        json: false,
        fail_not_measured: false,
        save: None,
        from: None,
        platform: None,
        probes_dir: PathBuf::from("tools/vcs-probes"),
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--dir" => args.dir = Some(value()?.into()),
            "--probe" => args.probes.extend(
                value()?
                    .split(',')
                    .filter(|p| !p.is_empty())
                    .map(String::from),
            ),
            "--json" => args.json = true,
            "--fail-not-measured" => args.fail_not_measured = true,
            "--save" => args.save = Some(value()?.into()),
            "--from" => args.from = Some(value()?.into()),
            "--platform" => {
                let name = value()?;
                let platform = Platform::parse(&name).ok_or(format!("unknown platform {name}"))?;
                args.platform = Some(platform);
            }
            "--probes-dir" => args.probes_dir = value()?.into(),
            "-h" | "--help" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    Ok(args)
}

/// Runs one probe script, echoing its lines to standard error as they arrive.
fn run(probe: &Probe, args: &Args) -> ProbeRun {
    let script = args.probes_dir.join(probe.script());
    let mut command = Command::new(&script);
    if let Some(dir) = &args.dir {
        match probe.folder {
            Folder::None => {}
            Folder::Positional => {
                command.arg(dir);
            }
            Folder::Flag(flag) => {
                command.arg(flag).arg(dir);
            }
            Folder::Env(var) => {
                command.env(var, dir);
            }
        }
    }
    eprintln!("== {}", script.display());
    let started = Instant::now();
    let mut stdout = String::new();
    let exit = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("could not start {}: {e}", script.display()))
        .and_then(|mut child| {
            let reader = BufReader::new(child.stdout.take().expect("piped stdout"));
            for line in reader.lines() {
                let line = line.map_err(|e| format!("reading its output: {e}"))?;
                eprintln!("[{}] {line}", probe.name);
                stdout.push_str(&line);
                stdout.push('\n');
            }
            let status = child.wait().map_err(|e| format!("waiting for it: {e}"))?;
            if status.success() {
                Ok(())
            } else {
                Err(format!("{} exited with {status}", probe.script()))
            }
        });
    let mut run = ProbeRun::from_output(probe.name, exit, &stdout);
    run.seconds = Some(started.elapsed().as_secs_f64());
    if let Some(save) = &args.save {
        save_run(save, &run, &stdout);
    }
    run
}

fn save_run(save: &Path, run: &ProbeRun, stdout: &str) {
    let write = |name: String, text: &str| {
        if let Err(e) = fs::write(save.join(&name), text) {
            eprintln!("vcs-gate: could not save {name}: {e}");
        }
    };
    write(format!("{}.out", run.name), stdout);
    if let ProbeStatus::Failed(error) = &run.status {
        write(format!("{}.err", run.name), error);
    }
}

/// A recorded run: NAME.out, and NAME.err when the probe failed.
fn recorded(probe: &Probe, from: &Path) -> Option<ProbeRun> {
    let out = fs::read_to_string(from.join(format!("{}.out", probe.name))).ok()?;
    let exit = match fs::read_to_string(from.join(format!("{}.err", probe.name))) {
        Ok(error) => Err(error.trim().to_string()),
        Err(_) => Ok(()),
    };
    Some(ProbeRun::from_output(probe.name, exit, &out))
}

fn main() -> ExitCode {
    let args = match args() {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    let Some(platform) = args.platform.or_else(Platform::current) else {
        eprintln!("vcs-gate: this OS has no section 13 targets; pass --platform");
        return ExitCode::from(2);
    };
    for name in &args.probes {
        if !PROBES.iter().any(|p| p.name == name) {
            let known: Vec<&str> = PROBES.iter().map(|p| p.name).collect();
            eprintln!(
                "vcs-gate: unknown probe {name}; known: {}",
                known.join(", ")
            );
            return ExitCode::from(2);
        }
    }
    let chosen: Vec<&Probe> = PROBES
        .iter()
        .filter(|p| args.probes.is_empty() || args.probes.iter().any(|n| n == p.name))
        .collect();
    if let Some(save) = &args.save
        && let Err(e) = fs::create_dir_all(save)
    {
        eprintln!("vcs-gate: could not create {}: {e}", save.display());
        return ExitCode::from(2);
    }
    let runs: Vec<ProbeRun> = match &args.from {
        Some(from) => chosen
            .iter()
            .filter_map(|p| match recorded(p, from) {
                Some(run) => Some(run),
                // A probe named with --probe but not recorded is a failed run.
                None if !args.probes.is_empty() => Some(ProbeRun::from_output(
                    p.name,
                    Err(format!("no {}.out in {}", p.name, from.display())),
                    "",
                )),
                None => None,
            })
            .collect(),
        None => chosen.iter().map(|p| run(p, &args)).collect(),
    };
    if runs.is_empty() {
        let from = args.from.as_deref().unwrap_or(Path::new("?"));
        eprintln!("vcs-gate: no probe output (NAME.out) in {}", from.display());
        return ExitCode::from(2);
    }
    let folder = args.dir.as_ref().map(|d| d.display().to_string());
    let report = Report::new(platform, folder, runs, args.fail_not_measured);
    let json = serde_json::to_string_pretty(&report.json()).expect("a JSON value serializes");
    if let Some(save) = &args.save
        && let Err(e) = fs::write(save.join("report.json"), format!("{json}\n"))
    {
        eprintln!("vcs-gate: could not save report.json: {e}");
    }
    let text = if args.json { json } else { report.table() };
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{}", text.trim_end());
    ExitCode::from(report.exit_code() as u8)
}
