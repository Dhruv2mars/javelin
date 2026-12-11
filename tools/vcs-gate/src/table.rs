//! The probes and the proof-gate table: every number in docs/architecture/vcs.md section 13.
//!
//! A row reads one key of one probe line, or says why no probe produces the number yet. A line
//! selector is "name k=v k>=n": the line's name, then conditions that pick exactly one line and
//! hold the measurement to the size the clause names (a run with --files 20000 prints no
//! "scan_warm files>=100000" line, so that gate shows as not measured, never as a pass).

use crate::{
    Folder::{self, Env, Flag, Positional},
    Gate, Measure,
    Platforms::{self, All, Linux, Macos},
    Probe,
    Rule::{self, AtMost, Below, Report},
};

/// Every script in tools/vcs-probes/ except gate.sh, with how it takes the folder to measure.
/// Adding a probe is one line here.
pub const PROBES: &[Probe] = &[
    Probe::new("model", Folder::None),
    Probe::new("log", Positional),
    Probe::new("sender", Folder::None),
    Probe::new("capture", Flag("--dir")),
    // The Linux watcher measures on this volume; on macOS the journal probe uses its temp folder.
    Probe::new("journal", Env("JAVELIN_WATCH_TEST_DIR")),
    Probe::new("layers", Positional),
    Probe::new("trash", Env("JAVELIN_PROBE_DIR")),
    Probe::new("runtime", Positional),
];

const WHOLE: &str = "Whole machine, head-to-head";
const OWN: &str = "Javelin's own numbers";
const MACHINE: &str = "Layers and the machine";
const CAPTURE: &str = "Capture";
const PUBLISH: &str = "Publish";
const DEPS: &str = "Dependencies";
const BUILD: &str = "Build cache and build tools";
const CRASH: &str = "Crash and recovery";

const HEAD_TO_HEAD: &str = "needs the head-to-head harness: 100 scripted agents replaying recorded sessions on a real repo, against git-worktree runs 1 and 2; no probe yet";
const NO_PROBE: &str = "no probe prints it yet";
const MANY_LAYERS: &str = "needs many live Layers of a real repo with agents writing; the probes measure one Layer, or idle clones, at a time";
const NO_DEPS: &str = "the dependency store (section 5) is not in the local core yet; no probe";
const NO_BUILD: &str =
    "the node build cache and tool integrations (section 6) are not built yet; no probe";
const NO_CRASH: &str =
    "needs the crash-injection harness (kill -9 and power cut at each step); no probe";

const fn gate(
    id: &'static str,
    section: &'static str,
    clause: &'static str,
    platforms: Platforms,
    measure: Measure,
) -> Gate {
    Gate {
        id,
        section,
        clause,
        platforms,
        measure,
    }
}

const fn read(
    probe: &'static str,
    line: &'static str,
    key: &'static str,
    rule: Rule,
    unit: &'static str,
) -> Measure {
    Measure::Read {
        probe,
        line,
        key,
        rule,
        unit,
    }
}

const fn not_measured(target: &'static str, reason: &'static str) -> Measure {
    Measure::NotMeasured { target, reason }
}

/// The gates, in section 13's order. One row per line, so the table reads as a table.
#[rustfmt::skip]
pub const GATES: &[Gate] = &[
    // Whole machine, head-to-head.
    gate("whole_disk_vs_run2", WHOLE, "at least 5x less disk than run 2 (the Rust target excluded)", All, not_measured(">= 5x less", HEAD_TO_HEAD)),
    gate("whole_entries_vs_run2", WHOLE, "at least 3x fewer entries than run 2, scoped work only", All, not_measured(">= 3x fewer", HEAD_TO_HEAD)),
    gate("whole_cpu_vs_run2", WHOLE, "at least 2x fewer CPU-seconds than run 2", All, not_measured(">= 2x fewer", HEAD_TO_HEAD)),
    gate("whole_swap", WHOLE, "no swap storm", All, not_measured("no swap storm", HEAD_TO_HEAD)),
    gate("whole_probe_p99", WHOLE, "probe p99 under 50 ms and no worse than run 2's", All, not_measured("< 50 ms, <= run 2", HEAD_TO_HEAD)),
    gate("whole_disk_vs_run1", WHOLE, "at least 10x less disk than run 1", All, not_measured(">= 10x less", HEAD_TO_HEAD)),
    gate("whole_cpu_vs_run1", WHOLE, "at least 5x fewer CPU-seconds than run 1", All, not_measured(">= 5x fewer", HEAD_TO_HEAD)),
    gate("whole_full_layers", WHOLE, "full Layers: absolute footprint, disk bytes and responsiveness; source-entry ratio about 1:1; dependency-entry ratio reported", All, not_measured("reported", HEAD_TO_HEAD)),
    // Javelin's own numbers.
    gate("own_cpu_sender", OWN, "CPU under 5% of one core on average (the sender, 100 Layers saving once a second)", All, read("sender", "sender_load layers>=100", "cpu_pct_of_core", Below(5.0), "%")),
    gate("own_memory_sender", OWN, "total memory under 200 MB (the sender's peak RSS, 100 Layers; 200e6 bytes in KiB)", All, read("sender", "sender_load layers>=100", "rss_peak_kb", Below(195_312.5), "KiB")),
    gate("own_cpu_memory_all", OWN, "CPU and memory of every Javelin process together (hooks, CLI, sender) under real agent load", All, not_measured("< 5% core, < 200 MB", NO_PROBE)),
    gate("idle_ram_per_layer", OWN, "idle RAM per Layer under 10 MB", All, not_measured("< 10 MB", NO_PROBE)),
    gate("create_return", OWN, "Create returns in under 50 ms (every create: the slowest of the runs)", All, read("layers", "create_return", "max_ms", Below(50.0), "ms")),
    gate("runtime_create", OWN, "Create returns in under 50 ms: the runtime's create of a full 100k-file Layer (one sample)", All, read("runtime", "setup files>=100000", "create_ms", Report, "ms")),
    gate("ready_scope_p95", OWN, "Ready p95 under 100 ms for a 10k-entry sparse scope from a warm base", All, read("layers", "ready_scope entries>=10000", "p95_ms", Below(100.0), "ms")),
    gate("ready_full_p95", OWN, "Ready p95 under 1.5 s for a full 100k-file Layer on APFS", Macos, read("layers", "ready_full entries>=100000", "p95_ms", Below(1500.0), "ms")),
    gate("ready_full_p95_linux", OWN, "full 100k-file Layer ready p95: the Linux target is set from measurement", Linux, read("layers", "ready_full entries>=100000", "p95_ms", Report, "ms")),
    gate("runtime_clone", OWN, "Ready for a full 100k-file Layer: the runtime's materialize (one sample)", All, read("runtime", "setup files>=100000", "clone_ms", Report, "ms")),
    gate("hook_runtime_p95", OWN, "Hook p95 under 30 ms end to end (edit tool, 1 path: the runtime's hook on a full 100k-file Layer)", All, read("runtime", "hook files>=100000", "p95_ms", Below(30.0), "ms")),
    gate("hook_edit_1_p95", OWN, "Hook p95 under 30 ms (edit tool, 1 path)", All, read("capture", "hook_exact files=1", "p95_ms", Below(30.0), "ms")),
    gate("hook_edit_10_p95", OWN, "Hook p95 under 30 ms (edit tool, 10 paths)", All, read("capture", "hook_exact files=10", "p95_ms", Below(30.0), "ms")),
    gate("hook_edit_100_p95", OWN, "Hook p95 under 30 ms (edit tool, 100 paths)", All, read("capture", "hook_exact files=100", "p95_ms", Below(30.0), "ms")),
    gate("hook_index_1k_p95", OWN, "Hook p95 under 30 ms: the Layer index a hook loads, 1k changed paths (compacted)", All, read("capture", "index paths=1000", "load_p95_ms", Below(30.0), "ms")),
    gate("hook_index_100k_p95", OWN, "Hook p95 under 30 ms: the Layer index a hook loads, 100k changed paths (compacted)", All, read("capture", "index paths=100000", "load_p95_ms", Below(30.0), "ms")),
    gate("hook_index_100k_log_p95", OWN, "the same index before compaction, 100k changed paths", All, read("capture", "index paths=100000", "log_load_p95_ms", Report, "ms")),
    gate("hook_shell_p95", OWN, "Hook p95 under 30 ms (shell: the hook asks the change journal within its budget, else marks the Layer dirty)", All, not_measured("< 30 ms", "no probe runs the shell hook; journal.sh times the checkpoint read (5 s budget), reported below")),
    gate("journal_read_p95", OWN, "the write-then-read latency of the FSEvents journal a shell hook asks (a checkpoint read; not the hook, which stops at its budget)", Macos, read("journal", "fsevents_read", "p95_ms", Report, "ms")),
    gate("watcher_round_trip_p99", OWN, "the watcher sentinel round trip a shell hook asks on Linux (the probe prints p99, not p95)", Linux, read("journal", "watcher_sentinels", "p99_ms", Report, "ms")),
    gate("status_p95", OWN, "Status p95 under 50 ms (the runtime's status of a full 100k-file Layer, in process; CLI start-up not included)", All, read("runtime", "status files>=100000", "p95_ms", Below(50.0), "ms")),
    gate("scan_warm_p95", OWN, "Stat scan of 100k files p95 under 300 ms warm", All, read("capture", "scan_warm files>=100000", "p95_ms", Below(300.0), "ms")),
    gate("scan_cold_p95", OWN, "Stat scan of 100k files: the cold number is reported", All, read("capture", "scan_cold files>=100000", "p95_ms", Report, "ms")),
    gate("save_to_node_runtime_p95", OWN, "Save-to-node p95 under 3 s end to end (hook to node acknowledgement, the runtime and its sender, mock node)", All, read("runtime", "save_to_node files>=100000", "p95_ms", Below(3000.0), "ms")),
    gate("save_to_node_p95", OWN, "Save-to-node p95 under 3 s (against the mock node)", All, read("sender", "sender_latency", "p95_ms", Below(3000.0), "ms")),
    // Layers and the machine.
    gate("active_layers", MACHINE, "100 active full Layers of the 100k-file repo, and the JS monorepo at the entry budget; 1,000 total; entries within the budget at every admission and promotion; the machine never freezes", All, not_measured("within budget, no freeze", MANY_LAYERS)),
    gate("creates_at_once_all_ready", MACHINE, "100 creates at once: time until all are ready", All, read("layers", "creates_at_once n>=100", "all_ready_ms", Report, "ms")),
    gate("creates_at_once_probe_p99", MACHINE, "100 creates at once: the probe p99 meanwhile", All, read("layers", "probe_during_creates", "p99_ms", Report, "ms")),
    gate("hibernate_p95", MACHINE, "Hibernate (lock, rename aside, scan, stub) p95 under 2 s for a full 100k-file Layer (the runtime, real scan)", All, read("runtime", "hibernate files>=100000", "p95_ms", Below(2000.0), "ms")),
    gate("hibernate_to_stub_p95", MACHINE, "trash.sh's hibernate up to the stub: lock, rename aside and stub over a plain stat walk, without the real scan and flush", All, read("trash", "hibernate_to_stub files>=100000", "p95_ms", Report, "ms")),
    gate("trash_drain", MACHINE, "the trash drain, with the byte check, measured separately (one full 100k-file Layer)", All, read("trash", "drain_checked files>=100000", "s", Report, "s")),
    gate("reopen_p95", MACHINE, "Reopen of a full 100k-file Layer p95 under 2 s on APFS (the probe does not check ignored and local files)", Macos, read("runtime", "reopen files>=100000", "p95_ms", Below(2000.0), "ms")),
    gate("reopen_p95_linux", MACHINE, "Reopen of a full 100k-file Layer p95: the Linux target is set from measurement", Linux, read("runtime", "reopen files>=100000", "p95_ms", Report, "ms")),
    gate("reopen_restores_local", MACHINE, "Reopen restores ignored and local files", All, not_measured("restored", "runtime.sh reopens a Layer with no ignored or local files")),
    gate("clone_page_sharing", MACHINE, "whether APFS clones share cached file pages; the cost of plain rg reading a clone", All, not_measured("reported", NO_PROBE)),
    gate("rg_ignored", MACHINE, "rg in a Layer never walks ignored folders", All, not_measured("never", NO_PROBE)),
    gate("twenty_adds_wall", MACHINE, "20 agents each adding a different package at once: wall time until all are linked, against one agent alone", All, not_measured("reported", NO_DEPS)),
    gate("hibernate_many_probe_p99", MACHINE, "hibernating 10 full Layers at once: probe p99 during the drain", All, read("trash", "hibernate_many layers>=10", "probe_p99_ms", Report, "ms")),
    gate("delete_in_place_probe_p99", MACHINE, "against deleting the 10 Layers in place: probe p99", All, read("trash", "delete_in_place layers>=10", "probe_p99_ms", Report, "ms")),
    gate("volume_tier", MACHINE, "a sparse-only run without setup reports its tier", All, read("layers", "volume", "tier", Report, "")),
    gate("sparse_only_shared_writes", MACHINE, "a sparse-only run meets the sparse numbers with zero writes into shared stores", All, not_measured("0 writes", NO_DEPS)),
    // Capture.
    gate("checkpoint_cost_100", CAPTURE, "checkpoint cost with 100 Layers live and writing, cold cache included: total CPU and disk reads per round", All, not_measured("reported", MANY_LAYERS)),
    gate("runtime_checkpoint_p95", CAPTURE, "checkpoint latency, one full 100k-file Layer, one changed file per round (not the 100-Layer CPU and reads)", All, read("runtime", "checkpoint files>=100000", "p95_ms", Report, "ms")),
    gate("runtime_first_checkpoint", CAPTURE, "the first checkpoint of a fresh full 100k-file Layer, cold (full scan)", All, read("runtime", "setup files>=100000", "first_checkpoint_ms", Report, "ms")),
    gate("full_scan_cost", CAPTURE, "full-scan cost, reported separately (1% of 100k files changed; also the Linux scan cost per round without the watcher)", All, read("capture", "scan_changed_1pct files>=100000", "p95_ms", Report, "ms")),
    gate("checkpoint_misses", CAPTURE, "write, then checkpoint at once, 10,000 times: misses at checkpoint (expected near zero)", Macos, read("journal", "fsevents_checkpoints pairs>=10000", "misses", Report, "")),
    gate("publish_misses", CAPTURE, "write, then checkpoint at once, 10,000 times: misses at Publish must be zero", All, not_measured("0", "the local core has no Publish probe")),
    gate("watcher_misses", CAPTURE, "Linux watcher: write-then-checkpoint 10,000 times with zero misses for ordinary writes", Linux, read("journal", "watcher_sentinels pairs>=10000", "misses", AtMost(0.0), "")),
    gate("mapped_pass_cost", CAPTURE, "memory-mapped writes: the pass cost (wall p50), Linux and macOS", All, read("journal", "mapped_pass", "wall_p50_ms", Report, "ms")),
    gate("mapped_pass_interval", CAPTURE, "memory-mapped writes: the interval the pass settles at", All, read("journal", "mapped_pass", "interval_s", Report, "s")),
    gate("mapped_hibernation", CAPTURE, "memory-mapped writes: zero lost at hibernation; the stale-Publish rate on Linux and macOS", All, not_measured("0 lost", NO_PROBE)),
    gate("watcher_coverage", CAPTURE, "Linux watcher coverage after a sender kill and after an overflow", Linux, not_measured("covered", NO_PROBE)),
    gate("disk_full", CAPTURE, "fill the host disk, and the Linux volume: no XFS shutdown, clean disk_full refusals", All, not_measured("clean refusals", NO_PROBE)),
    gate("watcher_overflows", CAPTURE, "watcher load: overflow rate (the probe's watcher load, not 100 building Layers)", Linux, read("journal", "watcher_load", "overflows", Report, "")),
    gate("watcher_reader_cpu", CAPTURE, "watcher load: sender (reader) CPU", Linux, read("journal", "watcher_load", "reader_cpu_s", Report, "s")),
    gate("watcher_sentinel_timeouts", CAPTURE, "watcher load: sentinel-timeout rate", Linux, read("journal", "watcher_sentinels", "timeouts", Report, "")),
    gate("watcher_load_100", CAPTURE, "watcher load with 100 Layers building: sender CPU, kernel queue memory, overflow and sentinel-timeout rates", Linux, not_measured("reported", MANY_LAYERS)),
    gate("fsevents_dropped", CAPTURE, "the FSEvents dropped-event rate under 100 building Layers, rescans limited to flagged folders", Macos, not_measured("reported", MANY_LAYERS)),
    gate("journal_replay", CAPTURE, "journal replay cost (FSEvents history of 100k files)", Macos, read("journal", "fsevents_replay files>=100000", "ms", Report, "ms")),
    // Publish.
    gate("publish_p95", PUBLISH, "clean Publish p95 under 250 ms at 50 publishes/s per repo (stretch: 500/s)", All, not_measured("< 250 ms at 50/s", "Publish runs on the node; the local core has no Publish probe")),
    // Dependencies.
    gate("deps_first_green", DEPS, "new Layer to first green build within 2x of a warm rebuild in the donor Layer (JS monorepo); registry crates never rebuilt (Rust); zero writes into shared stores", All, not_measured("<= 2x", NO_DEPS)),
    gate("deps_npm_ci_100", DEPS, "100 agents run npm ci at once with the same key: one install, the rest relink; entries added within 2k per Layer", All, not_measured("1 install, <= 2k entries", NO_DEPS)),
    gate("deps_twenty_adds", DEPS, "20 agents each add a different package: one full tree per new key; bytes, CPU and wall time reported", All, not_measured("reported", NO_DEPS)),
    gate("deps_killed_install", DEPS, "kill an install at a random point in 1 of 100 Layers: no Layer links an incomplete tree", All, not_measured("0 incomplete links", NO_DEPS)),
    gate("deps_layouts", DEPS, "hoisted layout for npm, yarn and bun; pnpm isolated layout; patch-package; private packages and thaw; Turbopack roots; private registry and Puppeteer", All, not_measured("works", NO_DEPS)),
    gate("deps_key_churn", DEPS, "new dependency keys and private trees per 100-agent run", All, not_measured("reported", NO_DEPS)),
    // Build cache and build tools.
    gate("single_flight", BUILD, "each target compiled once across 100 Layers; a 90 s target with 100 waiting Layers compiles once", All, not_measured("1 compile", NO_BUILD)),
    gate("duplicate_builds", BUILD, "duplicate builds per cache adapter (Turborepo, Nx, Bazel, sccache, Gradle)", All, not_measured("reported", NO_BUILD)),
    gate("rust_cpu", BUILD, "the Rust CPU win; Cargo reuse of a cloned target at a different path; disk saved by CARGO_INCREMENTAL=0", All, not_measured("reported", NO_BUILD)),
    gate("tool_hashing", BUILD, "Turborepo and Nx hashing cost without Git", All, not_measured("reported", NO_BUILD)),
    gate("git_feature_replacements", BUILD, "each Git-dependent feature replacement (section 6) works", All, not_measured("works", NO_BUILD)),
    // Crash and recovery.
    gate("crash_kill9", CRASH, "kill -9 during save, upload, update, hibernate, reopen and Publish: zero lost saves, zero corruption", All, not_measured("0 lost, 0 corrupt", NO_CRASH)),
    gate("crash_power", CRASH, "power loss: zero lost checkpointed saves, zero corruption", All, not_measured("0 lost, 0 corrupt", NO_CRASH)),
    gate("crash_hibernation", CRASH, "hibernation never loses a file under either, node_modules included", All, not_measured("0 lost", NO_CRASH)),
    gate("unclean_start", CRASH, "unclean-start recovery with the node reachable and unreachable, checking folder contents", All, not_measured("recovers", NO_CRASH)),
    gate("power_cut_many", CRASH, "power cut with several Layers checkpointing, one on an external disk: every acknowledged checkpoint survives", All, not_measured("all survive", NO_CRASH)),
    gate("recovery_time", CRASH, "recovery time and disk reads after a power cut with 100 live Layers", All, not_measured("reported", NO_CRASH)),
];
