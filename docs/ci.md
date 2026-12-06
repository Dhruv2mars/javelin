# CI

Every mirrored push runs one GitHub Actions workflow, `CI` (`.github/workflows/ci.yml`), and
`report.yml` posts its result to the Entire trail as the `github-actions` check the merge gate
requires. Every run is the whole suite: there is no post-merge-only work, so a trail's final
commit has run everything that main will.

## Rules

- **Everything before merge.** Gate 2 and the native packages used to run only after a landing
  on main. They now run in every CI run (`os.yml` calls `gate2.yml` and
  `native-packaging.yml`).
- **No hidden failures.** No retries (`.config/nextest.toml`: `retries = 0`), no
  `continue-on-error`, no skipped tests, no timeouts widened to pass. A test that needs one
  has a bug (AGENTS.md).
- **Never check less.** Lint rules, tests and required checks only stay or grow.
- **Diff selection never decides a reported run.** `tools/ci/affected.ts` narrows only the
  local pre-push hook.

## Shape

```
ci.yml
├── Checks (one job, every failure listed): cargo fmt (workspace + 3 tool crates), cargo deny,
│   actionlint, budgets.ts, tools/ci tests, the CI validator, TypeScript typecheck (bun check),
│   bun fmt --check, oxlint
├── Node / Cloudflare (workerd): wasm build, workerd tests, hosted acceptance
└── Linux | macOS | Windows: os.yml, one pipeline per OS (a matrix `needs` waits for every
    leg, so Linux tests used to wait for the Windows build)
    ├── Build: `cargo nextest archive` of every test target with clippy-driver as the
    │   workspace rustc wrapper (lint and build in one pass, -D warnings), the test list, a
    │   timing-balanced shard plan, the git shim and its probe
    ├── Test N: one shard of the archive on a RAM temp volume, the failing git shim first on
    │   PATH; checks it ran exactly its assigned tests, and that no test invoked Git
    ├── Record test timings (main only): smoothed per-test times into the cache
    ├── Release build: release workspace build, Gate 2's seeder, the workspace tests archived
    ├── Workspace / FS: clone-backed Layers on each filesystem (6 in all), plus the 20k-file bench
    ├── Gate 2 / FS / subject: reference model, javelin and negative controls, one job each
    ├── Native packages: packager tests (4 groups), package, reproducible build, download smoke
    └── Forge (Linux): the forge against the prebuilt CLI and node from the Build archive
```

## Why each speed-up holds

| Change | Evidence |
|---|---|
| Swatinem/rust-cache, not sccache | warm build+clippy: rust-cache 22 s Linux, 30 s macOS, 59 s Windows; sccache 92, 136, 204 s (94-99 % hits), measured 2026-12-06 |
| Toolchain from actions/cache | restore 0-4 s vs `rustup` install 8-11 s |
| Dependencies at opt-level 1 in dev/test | hashing a 32 MiB blob unoptimized dominated tests (`native_object_alloc` 17 s -> 4 s); level 1 tests as fast as 3 with a quarter less cold build (local 91 s vs 118 s) |
| Build once per OS (nextest archive) | shards, the forge and the Linux acceptance reuse one build; clippy is the compile itself |
| RAM temp volumes for tests | the durable SQLite settings (`synchronous=EXTRA`, F_FULLFSYNC) cost a cloud disk's flush per transaction. macOS: APFS RAM disk. Windows: an NTFS VHDX on an ImDisk RAM disk (a plain ImDisk volume breaks `canonicalize`, os error 1). Windows suite: 754 s on a Dev Drive with Defender off, 472 s on the RAM disk |
| Batch object writes (product) | the receiver stored each received object and its upload record in their own durable transactions; `Repository::put_objects_as` stores a batch in one. process.rs push 161 s -> 1 s locally (127 s on Windows), receiver 57 s -> 4 s |
| Test fixtures and splits | fetch.rs fixtures in one transaction (45 s -> 4.5 s); world_changesets one test per seed (47 s -> 13 s wall); collision_radar rounds checked in parallel (43 s -> 8 s); parity scenarios one test per storage |
| Gate 2 per subject, packager per group | ReFS Gate 2 was 614 s serial; the packager made about 7 clean CLI builds in one job (876 s macOS); four groups split by build |

## Sharding

`tools/ci/shards.ts plan` assigns whole test binaries (longest first) to the least-loaded
shard, splitting a binary into single tests when it alone exceeds a quarter of a shard. Times
come from `test-timings-<OS>-v1-*` in the Actions cache, which every main run refreshes
(`merge`: the mean of the recorded and the new time, so one slow run moves a test only half
way); seeds are in `.github/test-timings/`. A test with no recorded time counts as the median.

Coverage is proved twice. `plan` fails unless the shards partition the full test list (every
test exactly once). Each shard then runs `check`: its JUnit report must list exactly the
tests it was assigned, so a filter that drops or duplicates a test fails the shard.

## Budgets

Every job has `timeout-minutes` and, as its last step, `tools/ci/budget.sh SECONDS`, which
fails the job past its budget. `tools/ci/budgets.ts` (in Checks) fails CI if a job lacks
either or a budget exceeds its timeout; budgets given as inputs are resolved through every
caller. Per-OS budgets are the `budgets` and `gate2` inputs in `ci.yml`. A job whose
compiled-dependency cache missed (`RUST_CACHE_HIT=false`: Cargo.lock or toolchain changed)
is held to its timeout only and warns; the next run, which restores what it saved, is held
to the budget again. The native-package jobs get no such exemption: their time is clean CLI
builds the dependency cache does not shorten.

## Local hooks

`hk install` (hk 2.15, `hk.pkl`). pre-commit: rustfmt and oxlint on staged files, fixing
what they can. pre-push: `tools/ci/pre-push.sh` runs clippy `-D warnings` on the crates the
branch changed plus every crate that depends on them (`tools/ci/affected.ts`), and the
typecheck of a touched TypeScript app. Warm: 0.7 s; after a CLI edit 1.5 s.

`affected.ts` treats build configuration, `.github/`, `tools/ci/` and any path it does
not know as "everything", and docs as nothing. It reads the diff with `--no-renames`, so a
move counts its source path too.

### Hide-a-change proof

Selection may narrow local feedback only, so it was tested against a change built to slip
past it: commit `5a42327` (branch `ci/sub-1min-proof`) changed only
`tools/acceptance/daily-workflow.sh` (approve `--revision 2` became `--revision 1`). The selector
then in use returned no crates and only the `tools` lane, and the pre-push hook passed. The
full CI run (47625395351) failed `javelin-cli::daily_workflow
the_shell_version_runs_the_same_loop_against_a_node` on Linux and macOS: `daily_workflow.rs`
runs that script. The selector now maps files tests read at run time to the crates and lanes
that read them (`READ_BY`), and `affected.test.ts` pins this case. Reported runs never select.

## TypeScript

`bun check` (typecheck, 30 ms vs `tsc` 700 ms for the forge, same diagnostics), `bun fmt`
(printWidth 120, in each app's `bunfig.toml`), oxlint with the correctness, suspicious and
perf categories as errors over the apps, tools, probes and packages. Off, with counts:
`no-await-in-loop` (79, sequential by design: probes drive one process at a time),
`consistent-function-scoping` (20) and `no-shadow` (13), both style refactors for later.

## Results

Three consecutive full runs on 94b132a (47628485937, 47629374779, 47630289521), all green, every
job including Gate 2 and the native packages. Before: 150 runs, 2026-10-21 to 11-28.

| | Before p50 / p95 | After p50 / p95 |
|---|---|---|
| Push to every result (CI) | 22.5 / 29.1 min, without Gate 2 or packages | 10.4 / 10.5 min, everything |
| Gate 2 | 26.2 / 29.4 min, after landing on main | inside the same run |
| Native packages | 29.2 / 38.6 min, after landing on main | inside the same run |
| Billed job minutes per change | 761 (271 + 216 + 274) | 173-184 |

Slowest jobs (p50 / p95 seconds over the three runs): Windows packager tests (upgrade) 573 / 615,
Windows reproducible build 355 / 467, macOS packager (upgrade) 309 / 431, Windows packager
(repro) 369 / 427, Windows Gate 2 ReFS controls 208 / 286, Windows test shards 106-163 / 120-176,
builds 74-113 / 77-114, Checks 26 / 33. 5 of 59 jobs finish within 35 s.

**What is still over the target, and why.** The one-minute target is not reachable on free
hosted runners. The critical path is the packager tests, which must build the CLI from clean
sources in release mode (that is what they prove) on 2-4 cores: 4-10 minutes per OS. Next are
Gate 2 on Windows ReFS (the filesystem itself is slow) and the Windows test shards (a ~45 s setup
floor: RAM volume, archive download, checkout). The free tier also caps concurrency at 20 jobs
(5 macOS): two runs at once took 17 min instead of 10.

## Cost

The repository is public, so standard hosted runners cost nothing. Nothing in this design
needs an account change, a secret or a bill. Options that would cut wall time further, all
paid, none in the PR:

| Option | What it buys | Monthly cost |
|---|---|---|
| GitHub Pro / Team for the account | 40 concurrent jobs instead of 20 (macOS stays 5) | Pro $4; Team $4/user |
| Larger runners (4x cores) for Windows tests and packaging | the per-test Windows floor and the packager's clean release builds | billed per minute even on public repositories |
| macOS larger runners | more macOS slots than the free 5 | billed per minute |
