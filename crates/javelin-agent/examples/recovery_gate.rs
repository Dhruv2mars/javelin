//! What unclean-start recovery adds to a command on a machine already recovered this boot
//! (docs/architecture/agent-cli.md, "Recovery before every command"): `cargo run --release -p
//! javelin-agent --example recovery_gate -- [runs] [layers]`. It builds a temporary root with
//! `layers` live Layers, runs the gate once (the boot's pass), then times the gate in `runs`
//! fresh processes, each its first call (the boot ID read included), the way a command meets it.
//! Prints microseconds: p50, p99 and max.

use std::{env, path::Path, process::Command, time::Instant};

use javelin_layer::Runtime;
use javelin_machine::{Change, CreateOptions, Machine, MemoryContent, RepoName};
use javelin_model::{Mode, RepoPath};

fn child(root: &Path) {
    let machine = Machine::open(root).expect("open the root");
    let start = Instant::now();
    javelin_agent::recovery_gate(&machine).expect("the gate");
    let took = start.elapsed();
    println!("{}", took.as_nanos());
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--child") {
        return child(Path::new(&args[1]));
    }
    let runs: usize = args.first().and_then(|a| a.parse().ok()).unwrap_or(200);
    let layers: usize = args.get(1).and_then(|a| a.parse().ok()).unwrap_or(20);
    let dir = tempfile::tempdir().expect("a temporary folder");
    let root = dir.path().canonicalize().expect("canonical").join("root");
    let machine = Machine::init(&root).expect("init the root");
    let runtime = Runtime::new(&machine, &RepoName::parse("probe").expect("a repo name"))
        .expect("open the repo");
    let mut content = MemoryContent::default();
    let changes: Vec<Change> = (0..100)
        .map(|i| Change::Put {
            path: RepoPath::parse(&format!("src/f{i}.rs")).expect("a path"),
            content: content.put(format!("fn f{i}() {{}}\n").into_bytes()),
            mode: Mode::File,
        })
        .collect();
    let mut trash = runtime.trash().clone();
    runtime
        .repo()
        .bases()
        .build(1, &changes, &content, &mut trash)
        .expect("build base 1");
    for _ in 0..layers {
        let created = runtime
            .create(CreateOptions::default())
            .expect("create a Layer");
        runtime.materialize(&created.id).expect("materialize");
    }
    // The boot's pass, once.
    javelin_agent::recovery_gate(&machine).expect("the first pass");
    let exe = env::current_exe().expect("this probe");
    let mut micros: Vec<f64> = (0..runs)
        .map(|_| {
            let out = Command::new(&exe)
                .arg("--child")
                .arg(&root)
                .output()
                .expect("run a child");
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let ns: f64 = String::from_utf8_lossy(&out.stdout)
                .trim()
                .parse()
                .expect("nanoseconds");
            ns / 1000.0
        })
        .collect();
    micros.sort_by(f64::total_cmp);
    let at = |q: f64| micros[((micros.len() as f64 - 1.0) * q).round() as usize];
    println!(
        "recovery gate, recovered machine, {layers} Layers, {runs} fresh processes: p50 {:.1} us, p99 {:.1} us, max {:.1} us",
        at(0.5),
        at(0.99),
        micros[micros.len() - 1]
    );
}
