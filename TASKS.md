# Javelin build checklist

This file is the central hub's master checklist. A checked item requires evidence.
Implementation threads own one PR each and keep their own checklist in their worktree.

## VCS local core (feat/vcs-core, started 2026-12-10)

The locked spec is `docs/architecture/vcs.md`; the node draft (`docs/architecture/node-draft.md`,
sections 5 and 10) gives the local log's on-disk format. This push builds what does not depend
on the node protocol, in new crates beside the existing code. The node is a mock behind a trait.
A checked item names its evidence.

Crates: `javelin-model` (IDs, chunking, prolly trees, versions, change lists; no I/O),
`javelin-os` (full flush, atomic replace, file locks, boot and process identity), `javelin-log`
(the local save log), `javelin-machine` (layout, clones, budget, limits, trash, hibernation,
scope), `javelin-capture` (hooks, journals, scans, ignores, holds, guards), `javelin-sender`
(the sender, queues, the OS retry job, the node trait and mock).

Foundation (this branch):
- [x] The three architecture documents under `docs/architecture/` (commit fd78476).
- [x] Crate skeletons and shared types: `ContentId`, `RepoPath`, `Mode`, `LayerId`, `ActionId`,
  `DeviceId`, `Position`, `ErrorCode`; `javelin-os`; the `ChangeSource` journal contract.
  Evidence: 18 tests; clippy `-D warnings` on the workspace; `cargo check` for
  x86_64-unknown-linux-gnu and x86_64-pc-windows-gnu.

Wave 1 (one branch, worktree, subagent and trail each). The trails stack in this order:
core 148, model 143, log 145, sender 146, trash 147, capture 152, journal 154, layers 155. A box
is ticked when the area is built, verified here and through its Sol review.
- [x] 1. Model: chunking, prolly-tree folders, version records, change lists (`feat/vcs-model`,
  trail 143). Evidence: 35 tests; 1M-entry tree built in 513 ms, one change writes 4 to 5 nodes,
  a 100-path diff 3 to 7 ms, chunking 668 MB/s; checks for Linux, Windows and wasm32. Sol: three
  rounds, S1 to S3 fixed for every read; open dispute on whether `diff` must validate the
  subtrees it skips (hub decides; see the trail).
- [ ] 2. The local save log (`feat/vcs-log`, trail 145). Built: 48 tests over the simulated-disk
  fault model; append 77k/s at 1 KiB, a checkpoint is one flush (p50 4.9 ms), a writer's open
  0.29 ms with no flush. Sol round 1: 11 findings, all fixed with a failing test each; round 2
  pending.
- [ ] 3a. Layers: layout, clones, base copies and index, budget, adaptive limits
  (`feat/vcs-layers`, trail 155). Built: 45 tests; create returns p95 9.6 ms; a full 100k-file
  Layer ready p95 1,519 ms (target 1.5 s: missed by 19 ms); a scoped Layer of 11k entries ready
  p95 215 ms (target 100 ms: missed). Sol review pending.
- [ ] 3b. Trash queue with the byte check, hibernation, sparse scope (`feat/vcs-trash`, trail 147).
  Built: 48 tests, a SIGKILL at each step of a trash move, a drain, hibernation 1 to 8, reopen,
  widen and narrow; hibernate to stub for 100k files p50 435 ms (target 2 s); checked drain 4.1k
  to 5.6k files/s. Sol round 1: 15 findings, all fixed (75 tests); round 2 pending.
  On Linux every hibernate, narrow, drain and Update test failed (28 on the VM): a login's own
  `systemd --user`, `(sd-pam)` and `sshd-session` refuse inspection and counted as busy. Fixed:
  a refused process of this user that is non-dumpable or holds a capability this process lacks
  is reported as the system's, not counted (`37de16a`). Not built: close and the recovery
  folder, warm-folder re-clone.
- [ ] 4a. Capture: ignores, holds, guards, index and stat scan, save lock, hooks, checkpoints
  (`feat/vcs-capture`, trail 152). Built: 61 tests; stat scan of 100k files warm p95 127 ms
  (target 300 ms); hook for 1 file p95 19.4 ms, 10 files 28.5 ms (budget 30 ms) with an index of
  20k entries. Open: a hook loads the whole per-Layer index, so at 100k changed paths the load
  alone is 31 ms. Sol review pending.
- [ ] 4b. Change journals: FSEvents reader and cursors, the Linux fanotify watcher, the mapped
  pass (`feat/vcs-journal`, trail 154). Built: 38 tests on real FSEvents; 1,000 write-then-read
  pairs and 10,000 checkpoint pairs with zero misses. The fanotify kernel glue ran on the
  Linux VM as root: 10 tests pass, 10,000 write-then-sentinel pairs with zero misses. Sol review
  pending.
- [ ] 5. Process model: sender, lock, queue items, OS retry job, node trait and mock
  (`feat/vcs-sender`, trail 146). Built: 64 tests over an injected clock, 20 runs in a row. Sol
  round 1: 11 findings, 9 fixed, the unused offline-suffix exchange deleted, batch-ID replay
  disputed from the spec (accepted). Round 2: six findings (S2, S5, S6, S12, S13, S14), all fixed
  with a failing test each except the S14 refactor; 70 tests, 20 runs in a row; round 3 pending.
  Open: launchd did not start the job at load; check at a real login. On Linux the systemd path
  unit ran the command when an item appeared and not when the queue was empty.

Wave 2 (after wave 1 is integrated at the stack tip):
- [ ] The Layer runtime: save and checkpoint over the real log; hibernate, reopen and scope over
  the real scan (`feat/vcs-runtime`, trail 156, crate `javelin-layer`). Built: 15 tests (end to
  end, rebuild equals the folder, SIGKILL at every step of save, checkpoint, hibernate, reopen,
  widen and narrow, 100 Layers from 100 processes under a tight budget and one sender); 404
  tests across the seven crates; probe `tools/vcs-probes/runtime.sh`. At 100k files: hook p95
  20.6 ms, status p95 0.2 ms, save-to-node p95 2.0 s, reopen p95 1.5 s. Misses: hibernate p95
  10.9 s after a reopen (2.5 s on a first hibernation; target 2 s), and any scan right after a
  clone or rebuild takes 8 s, because a fresh clone's stats are not trusted for 2 s and capture
  clones each file to hash it (~80 us a file on APFS). The fix changes capture's trust rule:
  an owner decision. Not built: Publish, unclean-start recovery, the command line, the detached
  checkpoint finisher, the evict and warm-folder pressure steps. Sol review pending.
- [ ] Offline behaviour, unclean-start recovery, queued and frozen Publish (area 6;
  `feat/vcs-recovery`, trail 159 on trail 158, HEAD `35694dca`). Built: Publish from a Layer
  (pre-send checks, change list, the frozen request durable before any send, one outstanding
  per Layer, each node answer), offline save, checkpoint, hibernate and reopen, a queued
  Publish sent unchanged later, and `recover_machine`, the one unclean-start entry point in
  section 10's order. The `Node` trait gains `read_log` and `rebase` (default: unsupported);
  the node is still the mock. Checked: fmt, workspace clippy, clippy for the Linux and Windows
  targets, cargo deny, the packager test, 583 tests across nine crates without the FSEvents
  ones; SIGKILL at each named step of Publish and of recovery plus the power-loss model of the
  frozen request, 15 tests, 10 runs in a row. Probe `tools/vcs-probes/recovery.sh`, 100 Layers
  of 2,000 files: already recovered p50 17 us; after a restart 2.3 s (34 s before the agent's
  three fixes); one torn log 2.4 s; a queued Publish 2.5 s; disk reads not measured cold (a
  purge needs sudo). The lead's check found a recovery bug, fixed with two tests (`2797c348`):
  a folder replaced after the restart by a link or a file made recovery restore the files
  under it through the link, outside the Layer's folder, or fail with EEXIST on every command.
  No recovery-level test yet for: queue items against logs, the pending file and save lock,
  trash and budget (each has its own crate's tests). Not built: pins for a queued snapshot's
  bytes, `publish --update`, `layer update`, the session-record warning, the `offline` answer
  for older content. Not run on Linux. Sol review pending.
- [ ] `javelin core publish`, `layer close`, the recovery report, recovery before every
  command and the sender's start (`feat/vcs-core-publish` off `feat/vcs-recovery`; in progress).
- [ ] Agent interface: the JSON contract, status, doctor, under `javelin core` (area 7;
  `feat/vcs-agent`, trail 158 on trail 156, crate `javelin-agent`, HEAD `be551837`). Built: one
  output contract (one JSON object on stdout, exit 0 or 1), the Layer, checkpoint, hold, hook,
  trash, sync (mock node), status and doctor (25 checks) commands, hooks install for Claude
  Code, Codex, Cursor and Gemini CLI plus the retry job's files; `docs/architecture/agent-cli.md`
  records what section 11 leaves open. Checked: fmt, workspace clippy, 211 tests (cli, agent,
  layer, model), clippy for the Linux and Windows targets, cargo deny, the packager test. The
  lead's check found three hooks-install bugs, fixed with a test (`be551837`): a settings file
  behind a link was replaced by a plain file, a 0600 file came back 0644, uninstall left an
  empty `hooks` object. Not built: `publish`, `layer update`, `stack`, `layer close` answer
  `not_built` (area 6 and later); 9 of 22 error codes are reached by no command yet; commands
  never start the sender. Sol review pending.
- [x] Linux verification on the Instabox VM (2026-12-11; Debian 13, kernel 6.18, 4 vCPU, 8 GB;
  loop-backed XFS with reflink and ext4; stack tip `34e7532` plus `37de16a`). Tests: 371 pass on
  each filesystem (os 12, model 35, log 48, sender 64, machine 123 with the kill tests, capture
  89) and the 10 root-only fanotify tests. Probes (release):
  - model: chunking 786 MB/s; 1M-entry tree build 721 ms; one change writes 4 to 5 nodes; a
    100-path diff 3 to 5.5 ms.
  - log: 789k appends/s at 1 KiB; checkpoint p50 0.26 ms, where a full flush costs 0.23 ms (a
    virtual disk: not a real device flush); writer open 0.08 ms.
  - sender: start p50 1.3 ms; 100 Layers saving each second for 60 s cost 0.47% of a core and
    5.6 MB; save to acknowledged p50 1.0 s, p95 1.9 s against the mock.
  - capture: stat scan of 100k files p95 53 ms warm, 60 ms cold; hook p95 8.4 ms for 1 file,
    10.7 ms for 100; index load at 100k paths 34 ms.
  - journal: the fanotify reader took 268k events/s (551k events, 1.43 s CPU, 70 MB, no
    overflow); sentinel wait p99 0.38 ms; mapped pass 3 ms.
  - trash on XFS: hibernate to stub for 100k files p50 111 ms; checked drain 24k files/s; 10
    Layers stubbed in 2.4 s, drained in 43 s against 13.4 s deleting in place.
  - layers on XFS: create returns p95 0.9 ms; a full 110k-entry Layer ready p95 2.6 to 2.9 s
    (target 1.5 s: missed on this VM); a scoped 11k-entry Layer p95 297 ms (target 100 ms:
    missed); spare claim p50 9.4 ms; 50 creates at once all ready in 86 s, return p95 38 ms,
    load probe p99 61 ms meanwhile. On ext4 (sparse only, 20k files): ready 27 ms for 2,253
    entries.
  The box was cleaned (mounts, images, source, cargo cache, `btrfs-progs`) and stopped. Not run
  on Linux: the sender round-2 fixes (CI covers them) and btrfs (the VM kernel has none).
- [ ] Proof-gate runner over `tools/vcs-probes/` against the section 13 numbers
  (`feat/vcs-gate`, crate `javelin-vcs-gate`, entry `tools/vcs-probes/gate.sh`; trail 157).
  Built: a table of 68 gates for macOS with the spec clause, probe line, key and target of
  each; 25 tests on recorded output; exit 0, 1 on a miss, 2 on a probe failure. First real run
  on this Mac (26 minutes): 11 pass, 2 miss (a scoped 11k-entry Layer ready p95 165 ms against
  100 ms; the hook's index load at 100k changed paths 30.3 ms against 30 ms), 14 reported, 41
  not measured (head-to-head, dependencies, build cache, crash and recovery, Publish have no
  probe). With the runtime probe's rows (`ab63101d`): 76 gates, 14 pass, 3 miss, 19 reported, 40
  not measured; the third miss is hibernate p95 11.15 s against 2 s (see the capture trust rule
  under the runtime item). Sol review pending.

Conflicts between the existing code and the locked spec (the spec wins):
- Content IDs: `javelin::ObjectId::for_blob` hashes a kind tag plus the bytes; the spec names a
  file by the plain SHA-256 of its bytes. `javelin_model::ContentId` is the plain hash.
- Storage: the existing client keeps objects, Layers and checkpoints in SQLite
  (`src/repository.rs`, `src/layer.rs`); the spec's Layer truth is base version plus an
  append-only save log in segment files, and the hot save path never writes the local store.
- Upload: the existing outbox (`src/outbox.rs`) uploads from the capturing command; the spec
  has one on-demand sender per machine and the logs themselves as the queue.
- Version hash: `src/domain.rs` hashes the root tree into the version ID; the spec's version hash
  covers the previous hash, number, publisher, source Layer, action ID, change list and
  session-record hashes, not the root tree. `javelin_model::version` follows the spec.
- Trees and chunking: `src/tree.rs` is one flat tree per version and `src/` has no chunking; the
  spec has per-folder prolly trees and content-defined chunks above 4 MiB.
- Framing: the outbox frames with SHA-256; the save log frames with CRC32C as the node draft says.
- Trash: `src/workspace.rs` deletes Layer folders without records or a byte check; the spec's
  trash queue replaces it.
- Error codes: the spec's table has thirteen codes and none for bad input, a missing Layer,
  damaged storage, a held lock, an I/O failure or an unsupported volume, though every error must
  carry a code. `ErrorCode` adds `invalid_input`, `not_found`, `corrupt`, `busy`, `conflict`,
  `io_error`, `unsupported` and `large_file_held` (the size-cap hold). The owner should confirm
  these names in the spec before the agent interface ships.
- Paths: a name only one platform cannot hold (a Windows device name, names differing only in
  case) stays a valid repository path; the platform holds it when it materializes the Layer.
  `RepoPath` refuses only what escapes the root or aliases `.javelin`.
- Commands: `javelin status`, `sync` and `layer` talk to the current node. The new engine's
  commands go under `javelin core` until the node protocol is locked and the old path is removed.

Follow-ups found on the way:
- Reference-root caching for tree reads belongs to the Layer runtime (model Sol S4).
- The trash drain is single-threaded: 10 hibernated Layers drained in 279 to 346 s against 58 to
  75 s deleting in place.
- Hooks need a per-Layer index with single-path lookup (capture: the whole index is loaded).
- Under load the FSEvents history replay takes about 300 ms, so hooks fall back to "dirty
  since" and checkpoints to scans; the read boundary is a marker file, not only a flush (the
  spec's wording should follow).
- A burst of 100 creates returned at p95 5.4 s on a loaded machine: F_FULLFSYNC of the Layer
  record waits on the clones' metadata. F_BARRIERFSYNC would fix it at a durability cost: an
  owner decision.
- FSEvents history purged by age without a UUID change is not detected.
- FSEvents under load (2026-12-11): with another process loading fseventsd, a write was once
  followed by a Clean read that did not report it (`write_then_read_a_thousand_times`: 1 miss
  in about 6 loaded runs), reads and registrations fail with "cursor table busy" after 10 s,
  and at a load average of 60 all ten FSEvents tests fail. A lost change is the one thing the
  reader must never do; the journal agent is on it (trail 154). Not fixed yet.
- Saves without clones (2026-12-11, found by CI on Windows): where the volume cannot clone,
  capture reads a file between two stats and accepts when they are equal. A same-size
  overwrite inside one timestamp tick leaves them equal, so a torn file can be saved: seen on
  NTFS, and by the same argument possible on ext4 with Linux before 6.13 (CI's kernel and the
  VM's are newer). Fixed on trail 152 (`e0819975`): a file is read from a clone where the volume
  clones; else under a Linux read lease (`F_SETLEASE F_RDLCK`), or on Windows through an open
  that denies writers; else it is saved only when its timestamps are older than 3 s, and a
  younger file is reported unsettled and stays dirty. A file that could not be read safely is
  never saved and is in `Report::unread()`. Checked: 302 tests on macOS, clippy for the Windows
  and Linux targets, javelin-capture 62/62 on ext4, XFS and tmpfs on the Linux VM and 15 runs
  in a row on ext4 and on tmpfs. Windows waits on CI. Cost on a volume without clones (HFS+):
  hook p95 6.9 to 17.9 ms, a pre-Publish scan 2.95 s.
  Owner decision: the lease and the exclusive open reach the writer. On Linux a writer's
  `open` waits until the read ends (an `O_NONBLOCK` open gets EWOULDBLOCK); on Windows a
  writer's open fails with a sharing violation during the read. The alternative is the 3 s
  timestamp window everywhere, which never touches a writer but delays every save of a fresh
  file by up to 3 s.
- Windows, local core: the trash, hibernation and scope changes refuse (no anchored moves);
  their scenario tests are Unix-only and one Windows test checks the refusal. There is no boot
  ID on Windows, so the budget is never recounted after a restart there (that test runs where
  the boot ID is read). Two more capture failures on Windows (a scan with holds: "Access is
  denied"; an exact-path hook that saves nothing) are fixed on trail 152 (`b63d48e0`, `93040e10`);
  Windows waits on CI.
- Linux: the disk reserve counts bytes only. The layers probe's burst of 100 creates ran a 16 GB
  XFS volume out of inodes (XFS caps inode space at 25% of a small volume) and failed inside
  materialize with ENOSPC while bytes were free. The create check should also count free inodes
  (`statvfs` `f_favail`) against the Layer's entries.
- Linux ready times miss both targets on the 4-vCPU VM (full 2.6 s, scoped 0.3 s); measure on
  the reference Linux machine before tuning.
- Windows: a durable `write_atomic` flushes the renamed file to force NTFS's log through the
  rename; no power-cut test has confirmed it. A Windows materializer must check by identity
  that a folder it writes into is not `.javelin` (NTFS short names vary). Neither matters until
  Windows is a supported platform for the local core.
- Sol reviews: the Codex quota ran out on 2026-12-11 (back 2026-12-15 12:54). Done: model
  (3 rounds), foundation (2), sender (2), log (1), trash (1). Not yet run: log round 2, trash
  round 2, sender round 3, and round 1 for capture, journal, layers, runtime and the gate runner.
- Area 6 readings of sections 9 and 10 for the owner to confirm: (1) the "clean close" mark
  is a per-Layer open mark holding the boot ID, removed by hibernation and `close`; (2)
  "modified after the restart" is mtime or ctime later than the boot time; (3) a path the log
  or base expects and the disk lacks is restored and reported as missing (the table has no
  row; an unsaved delete made before the crash is undone); (4) the node's tail is appended
  only when its frames re-encode byte for byte, else the resend path; (5) the node's
  un-checkpointed tail is kept under `<layer>/recovered/node/`, not the hibernation stash; (6)
  recovery intents are not flushed (a power cut starts a new boot, which recovers again); (7)
  the retry job is installed by `hooks install` only, never per queue; (8) recovery ignores
  capture's `trusted` flag and checks unlogged paths by stat, as section 10 says.
- Conflict: `docs/build-contract.md:57` says a published Layer becomes read-only; vcs.md's
  per-path reference state assumes the Layer goes on after Publish. Area 6 followed vcs.md.
  The build contract needs the owner's edit.
- Recovery: a path deleted after the restart and before the first Javelin command is restored
  as missing (nothing dates a delete; the parent folder's mtime could). A restore makes its
  folders without following a link but is not root-anchored like the machine crate's moves.
- When `snapshot.rs` from trail 152 merges under area 6, Publish's "nothing unread" check must
  use `Report::unread()` in place of `report.uncertain`.
- `javelin core hooks install` rewrites a tool's JSON file with sorted keys: the meaning is
  kept, the user's key order and formatting are not. Keeping order needs serde_json's
  `preserve_order`, which changes map order for every crate in the build: check nothing hashes
  or pins JSON key order first.
- The runtime opens the trash on `<root>/trash`, so the trash's own `items` and `records`
  folders count as unrecorded entries; `javelin core` filters them in its reports only.
- `javelin-layer` `tests::kills::a_hibernation_killed_at_any_step_loses_nothing` failed once
  (2026-12-11, 1 of 33 runs, while four agents were building; the message was not captured). 12
  quiet runs and 20 runs under four parallel copies then passed. Unexplained; capture the
  output if it shows again.

## Direction of 2026-10-26

`docs/direction.md` records the user's answers: two products (CLI and the javelin.codes
forge), no managed hosting, superposition visibility, Layers that follow their owner, and
CI left open. Work from it, in roughly this order:

- [x] Clean up Git: merge #92 and #93, close #2, archive the Plan A branches as
  `archive/*` tags, delete every merged branch.
- [x] Record the direction and amend the contract, the online design, the Git 3.0
  direction, README and AGENTS.md.
- [x] Token transport: bearer tokens on the wire, outbox refresh through the control
  plane, network control-plane client, `node_unavailable` for 5xx.
- [x] History verification proportional to new versions (trust anchor).
- [x] Forge read-only pages: repo home, file, history, version diff (`apps/forge/`).
- [x] First real deploy of the Cloudflare node on the owner's account, free tier only;
  settle every unverified free-tier limit.
- [x] Superposition storage format: salted commitments for hidden tree entries, identical
  IDs for every reader. Must land before any real repository is stored. Format 10,
  `.javelinpolicy`, `Open`/`Opened`; tests in `tests/superposition.rs`,
  `crates/javelin-protocol/tests/superposition.rs`, `crates/javelin-node/tests/fork_hidden.rs`.
  - [x] Wire the caller's role into the node's reads and `check_writer` into its writes
    (`crates/javelin-node/tests/wire_hidden.rs`).
  - [x] Authorize Layer object reads, so an unpublished hidden edit cannot be confirmed by ID
    (uploads are recorded per principal; `wire_hidden.rs`).
  - [ ] Apply named groups from the control plane.
- [ ] Path audiences, disclosure delay, embargo and the public frontier on the node, CLI
  and forge.
  - [x] Disclosure delay, embargo and the public frontier on the node (`disclosure.rs`,
    format 11 `object_access.since`), CLI (`javelin frontier`, `delay`, `embargo`) and forge
    (frontier as the head, "delayed" notice). Tests: `crates/javelin-node/tests/wire_frontier.rs`,
    `apps/forge/test/frontier.test.ts`. macOS only; Linux and Windows unverified.
  - [x] Trail 3's `ListRequests`, `ReadReview` and `LayerCreate` refuse callers without a
    role before any lookup; signed-out `attach` and `sync` stop at the frontier
    (`wire_frontier.rs`, `crates/javelin-cli/tests/frontier.rs`).
  - [ ] Outside contributors (signed in, no role) are refused every Layer, Publish Request and
    check message so none can name a held version. Let them reach their own Layers, based
    at or below the frontier, once a Layer records who created it.
  - [ ] `--embargo` on `javelin request publish`; until then `javelin embargo --operation ID`
    precedes the Publish.
- [x] Node budget: refuse with `quota_exceeded` before a write crosses a free-tier limit
  (feat/node-budget). `budget.json` (storage bytes, rows written per UTC day, largest object;
  Free-plan defaults), enforced in `wire::handle` before any state changes on both nodes;
  `ReadUsage`/`Usage` and numbers in the refusal for Maintain only; `PUT /admin/r/{repo}/budget`
  on Cloudflare; `javelin node usage`. Evidence: parity budget scenario on `Directory` and
  `PageStorage`, conformance `run_budget` on loopback and `wrangler dev`, `crates/javelin-cli/
  tests/budget.rs`.
  - [ ] Budget rows across repositories on one Cloudflare account (the daily quota is per
    account; each repository counts only its own), and admin pushes.
  - [ ] A CLI for the owner to change the budget (today: the admin route, or `budget.json`
    and a restart on a self-hosted node).
  - [x] Deployed as version `c17e6ce3` on Workers Free; conformance 3 passed against it.
- [ ] The deployed `repo_conformance_20261026` (provisioned at repository format 10) no longer
  opens: format 11 shipped without a migration, so its `state` is `unsupported repository format
  10`. Migrate format 10 stores, or retire that test repository.
- [x] Layer writer lease and `javelin layer take` (replaces D21).
- [x] The pull request loop from the CLI: `javelin request open|revise|comment|approve|show|
  list|publish` over the wire with operation IDs, and D7 queueing (revise and publish queue,
  open, approve and comment refuse). New wire messages `LayerCreate`, `ListRequests` and
  `ReadReview`; `open` and `revise` upload the Layer's changes to the node. Evidence:
  `crates/javelin-cli/tests/requests_sync.rs` against the node's server with real tokens.
- [x] `javelin sync`: replays the outbox, fetches from the attached head as trust anchor,
  advances the local World and rolling base, rewrites `attach.json`; refuses
  `local_world_diverged` and a chain that misses the anchor (`chain_mismatch`).
- [x] Requests and sync under #99's audiences, and #101's guard shared: `javelin sync` and
  `layer take` follow the node through one path (`cli_sync::follow`: `fetch_opened` from the
  attached head, openings stored as attach stores them, `follows_attachment` widened to any
  attach or sync World with the attached tree and no Publish receipt, node-confirmed
  recovery of an interrupted sync). `ReviewDetail` drops the plain snapshot tree and sends a
  revision's checkpoint only when the caller may read it. Evidence: `requests_sync.rs`
  `sync_and_request_show_follow_the_callers_audiences`,
  `a_sync_stopped_before_attach_json_is_finished_by_the_next_sync`, `layer_lease.rs`.
- [x] Checkpoint upload on capture (U5's CLI call site): every capture on an attached Layer
  queues its checkpoint in the outbox and delivers it within the 2 s budget; outages queue and
  replay on the next capture or `javelin sync`; only the lease holder uploads (`layer_stale`
  otherwise); `forbidden` uploads are decided, not queued forever; `javelin status` reports
  each Layer. Evidence: `crates/javelin-cli/tests/capture_upload.rs` against the node's server
  with real tokens.
  - [ ] The bytes of a path outside the writer's audiences reach the node before the append is
    refused (served to nobody outside the audience). A client-side check would need the
    caller's audiences.
- [x] One Rust node core on Cloudflare through wasm, replacing the TypeScript Worker
  (`feat/node-core-wasm`). `javelin` without `fs` and `javelin-node` without `native` build
  for wasm32; `Storage`/`Coordination` in `crates/javelin-node/src/storage.rs`; the Durable
  Object runs the core with SQLite on a page-row VFS (`crates/javelin-node-cloudflare`).
  Conformance (admin + protocol v2) passes on the self-hosted node, `wrangler dev` and the
  deployed Worker; parity test in `crates/javelin-node-cloudflare/tests/parity.rs`; Free-plan
  measurements in `tools/node-cloudflare/README.md`. TypeScript node and `tools/spike-do` deleted.
  - [x] Requests and sync (trail 3) and the public frontier (trail 19) folded into the core:
    request reads, delay, embargo and release, frontier filtering and `LayerCreate` run in
    the Durable Object; parity and the wire conformance cover a request loop and a held
    version.
  - [ ] Rerun the hosted acceptance `target_*` now that `LayerCreate` reaches a remote node.
  - [ ] Fork on the Cloudflare node (`NodeLink::fork` across two objects).
- [ ] Forge connects a provider account through OAuth and provisions the node there.
- [ ] Forge on javelin.codes once the domain is bought.
- [x] Forge live on Vercel at https://javelin-codes.vercel.app (Hobby, CLI deploys with
  `bun run deploy` in `apps/forge` from `main`): landing page at `/` with install status
  (installers coming) and open-by-node-URL, SPA fallback and security headers. Proved
  against a tunneled `javelin-node serve`.
- [x] CI for building Javelin: Buildkite (free `linux-small` queue) runs fmt, clippy and tests
  on every push and reports to the trail as a gate. Decided 2026-10-28.
- [ ] CI inside Javelin for its users: not decided yet (the user's call). No work planned.
- [x] Gate 2 failures of 2026-10-26 (#96 xfs discard, #98 apfs concurrent capture):
  the first was a product gap. A Layer discarded or published, then killed before the
  trash move, kept a live directory until a reclaiming command ran. The next command
  naming the Layer now finishes the move. The second was a probe timing assumption. The
  concurrent-rewrite check now waits for 4 distinct checkpoints, not a fixed 3 s window.
- [x] Gate 2 `crash/interrupted-create-recovers` assumes timing too. Its kill points came
  from the fastest of 3 timed creates. One of 6 local APFS runs timed a 2.8 s create (usual
  ~50 ms), so all 7 kills landed after exit: "only 0 kills landed". Now it kills at observed
  states: held at the store lock with its Layer recorded (`gate2_seed --hold-store`), and
  after its directory appears but before exit. Trail https://entire.com/et/dhruv2mars/-/trails/14.
  APFS: 9 of 9 runs VERIFIED, including slowed creates; the old check reproduced "only 0
  kills landed" with slow timing creates. Linux: Buildkite runs the crash clause. Windows:
  not run.

## Move to Entire (2026-10-27)

GitHub suspended the Dhruv2mars account on 2026-10-27. The repository moved to Entire
with every branch intact; trails replace PRs, Sol is the only reviewer, and checks run
locally on macOS. Since 2026-10-27 Buildkite runs fmt, clippy and tests on Linux for
every push (`.buildkite/pipeline.yml`).

- [x] Point `AGENTS.md` and the contract at trails and local checks.
- [x] Land the open work as trails. All merged on 2026-10-28 after a green Buildkite build,
  local macOS checks on the merge result and a Sol approval: #99 superposition (trail 7),
  #101 Layer lease (trail 5), forge on Vercel (trail 6), Gate 2 create probe (trail 14), CLI
  requests and sync (trail 3), public frontier (trail 19), node core on wasm (trail 18).
  On 2026-10-29, the same way: flaky-test fixes (trail 42), node budget (trail 25), members
  and roles (trail 38), Publish and import on attached clones (trail 40), Layer lifecycle
  (trail 28) and the npm release tooling (trail 23). The forge was redeployed from `750b51f`.
- [x] End-to-end daily-workflow acceptance: two clones, Layers, request, review, publish and
  sync against a self-hosted node (trail 22, merged 2026-10-28; see below).
- [x] `tests/native_object_access.rs::concurrent_row_replacement_never_mixes_metadata_and_payload`
  flaked once on Linux (Buildkite build 25 on main `686a470`: `repo.has_blob(id).is_ok()`
  failed); the rebuild (32) and the same commit's branch build (22) passed. Find what
  `has_object` returns there. It was `Busy`, not a torn read: the suite took 7.60s against
  1.2-1.5s in passing builds, the 5s busy timeout, and a reader held off that long gets
  `Busy("database is locked")`. The read transaction holds its shared lock from the row
  lookup through the blob reads, so a writer cannot commit between them. The test now
  accepts `Busy` and still fails on any other error (`fix/flaky-tests`).
- [x] `crates/javelin-node/tests/loopback.rs::browsers_may_read_but_never_write` reset 2 of 8
  runs on macOS. A stray local connection to the reused ephemeral port (another worktree's
  `javelin attach` retrying a dead node, or T3 Code's port probe) used one of the server's
  `Some(7)` connections, so it closed the listener under the test's last request. The server
  read and drained every body; the test now serves until the process exits
  (`fix/flaky-tests`).
- [x] `crates/javelin-cli/tests/attach.rs::attach_leaves_a_store_another_writer_created_alone`
  failed about 1 run in 6 on macOS. T3 Code probes every new loopback listener (`GET /`, a TLS
  hello); the probe panicked the fake node's thread, attach's next request was refused, and
  the fake "other writer" never ran. Attach deleted nothing. The fake node now handles each
  connection on its own thread and drops one that is not a request; the test sends both
  probes itself (`fix/flaky-tests`).
- [x] On a loaded Mac, `loopback.rs` `publish_layer_over_loopback_replays_the_recorded_outcome`,
  `wire_auth.rs` `a_layer_limited_token_uploads_objects_but_writes_only_its_own_layer` and
  `wire_hidden.rs` `an_upload_never_confirms_a_hidden_object_but_its_uploader_reads_it_back`
  reset, and `outbox_replay.rs` counted 2 forwards for 1. Not a server reset and not a
  duplicate send: every one of 14 failures under load had T3 Code's port probe (`GET /` or a
  TLS hello) in it. The probe used one of `serve`'s `Some(n)` connections, so the listener
  closed under the test's last request; at the outbox proxy it was counted as a forward.
  Load only widens the window. The server reads and drains every request, and an outbox
  write is never resent on a reset (`retry_reset: false`); a record left queued is resent
  under the same operation ID, whose outcome the node replays. These tests now serve with
  `wire_support::serve_until_joined`, which stops on a flag between connections like the
  `checkpoints` and `stack` nodes, and the proxy forwards only requests for the node
  (`fix/flaky-tests`).
- [ ] Tests that dial `closed_url()` (`attach`, `wire_support`, `daily_support`) bind a port,
  drop it and dial it, so another test's listener can get that port and the connection. A
  stray `POST /v2/r/demo` from one of them still counts against a `Some(n)` node serving
  `demo`. Dial a port no test can be handed instead.
- [x] Forge deploys to Vercel from the CLI (`bun run deploy` in `apps/forge` from `main`),
  since Vercel's Git integration cannot follow Entire. The landing page says installers are
  coming instead of pointing at GitHub releases. Production redeployed from `c675585`.
- [ ] Release binaries on npm (decided 2026-10-28; GitHub Releases is gone and Entire hosts no
  release files): wrapper `@dhruv2mars/javelin` plus one package per platform, `npm i -g` or
  `bun add -g`, and a curl installer that reads the same tarballs from `registry.npmjs.org`
  (trail 23, `feat/release-install`). The first real publish waits for the user's go-ahead
  and their npm login.
  - [x] Built and proved on trail 23: npm's postinstall links the native binary over the
    `sh` bin shim, bun uses the shim (no Node at runtime); `tools/release/release.ts` builds,
    packs, serves a loopback registry and runs `npm publish` (`--dry-run`); `install.sh`
    checks the registry's `dist.integrity`. `npm i -g`, `bun add -g` and curl proved on macOS
    arm64 and, on Buildkite, Linux amd64 and arm64 (`tools/release/proof.sh`). macOS x86_64
    built, never run.
  - [ ] First publish: `publish --tag latest`, `INSTALLERS_PUBLISHED = true`, deploy the
    forge, rerun the proofs against npm.
- [x] GA platforms are macOS and Linux; Windows ships as experimental and untested until a
  runner exists. Decided 2026-10-28.
- [ ] Windows runs again (2026-11-22): GitHub `CI` runs Rust on Windows and the workspace
  probes on every mirrored branch push (except `archive/**`); Gate 2 runs on GitHub after
  landings on main that touch its paths, or on demand. Buildkite still runs Gate 2's crash
  clause on Linux (trail 14). The Windows `database is locked` flake under
  concurrent Layer creates is parked: its traced run `40442668503` is unreadable, and
  the cause is unconfirmed (lead: slow journal create/delete on a loaded Windows disk).
- [ ] Delete the temporary `diag/windows-layer-busy` branch from origin once the parked
  Windows flake no longer needs its tracing. Merged branches were deleted on 2026-10-28.
- [x] GitHub mirror onboarding (github-mirror skill, 2026-11-22): trails 77 (mirror CI +
  `report.yml`), 78 (Windows lint, workerd wasm tools), 79 (Windows tests advisory) merged;
  GitHub PRs 99/101/103 closed (their commits were already on main); repo settings set and read
  back; `~/dev/github/javelin` enrolled; javelin added to the `dhruv2mars-github-actions`
  installation; plugin gate requires `github-actions`; throwaway trail 80 (failing CI) was
  refused by the gate and closed.
- [x] `.github/workflows/` runs again on the GitHub mirror (2026-11-22): `CI` on every
  mirrored branch push (except `archive/**`) (Linux, macOS, Windows, forge, node, workspace probes), reported to the
  trail gate as `github-actions`. `Licenses` (cargo deny) runs on the same pushes, outside the gate.
- [x] (fixed on ci/sub-1min, 2026-12-06) `Native development packages` fails on main on all 3 OSes (2026-11-22, run
  44990370735): the packaging tests' source copy lacks the workspace member
  `crates/javelin-node-cloudflare` (`failed to load manifest for workspace member`). It runs
  outside the trail gate.
- [ ] Trail branches cut before the mirror CI (trails 44 to 49) carry the old main-only `CI`
  trigger, so they get no `github-actions` check until rebased onto main.
- [x] (fixed on ci/sub-1min: rusqlite 0.41) `cargo deny` fails on main: RUSTSEC-2026-0459 (C SQLite < 3.54.0, uninitialized
  page-cache memory with a mismatched `-wal`), libsqlite3-sys 0.38.2 via rusqlite 0.40.2.
  Fix: a rusqlite that takes libsqlite3-sys >= 0.39. Found 2026-11-22.

## CI under one minute (ci/sub-1min, 2026-12-06)

One trail. Target: every required check's result under 1 minute at p95 from push; slowest job
under 35 s; never by checking less (no retries, skips, continue-on-error or wider timeouts).
Baseline (150 runs, 2026-10-21..11-28, `tools/ci-audit/audit.ts`): CI p50 22.5m / p95 29.1m,
Gate 2 26.2m / 29.4m, Native packaging 29.2m / 38.6m. Numbers and budgets: `docs/ci.md`.

- [x] Re-audit with the jobs API (`tools/ci-audit/audit.ts`).
- [x] Measure on Windows: nextest on the runner disk, Dev Drive with Defender off (754 s wall),
  NTFS VHDX on an ImDisk RAM disk (472 s, 731/731 pass). A plain ImDisk volume breaks
  `std::fs::canonicalize` (os error 1), so the VHDX sits on it. Test jobs use RAM temp volumes.
- [x] Root cause of the slow tests: one durable SQLite transaction per object. The receiver
  stored each received object and its upload record in separate transactions (8192 fsyncs
  for a 4096-blob push); `Repository::put_objects_as` stores a batch in one. process.rs push
  161 s -> 1 s, receiver 57 s -> 4 s, fetch.rs 45 s -> 4.5 s (fixtures batched), the
  world_changesets property test split per seed (47 s -> 13 s wall).
- [x] collision_radar (43 -> 8 s) and parity (one test per storage) done.
- [ ] Remaining slow tests: daily_workflow shell/two-people, corruption flips, attach; split
  or batch their fixtures (none is on the critical path today: the packager jobs are).
- [x] Fix capture_upload's Windows flake; drop `continue-on-error` so Windows gates. The tests
  assumed a first upload beats the CLI's 2 s budget; they now wait on completion (60 s budget)
  and keep the real 2 s only where the budget itself is tested.
- [x] Fix Native packaging on main (source copy lacked `crates/javelin-node-cloudflare` and
  `.cargo/config.toml`).
- [x] Fix `cargo deny` on main (RUSTSEC-2026-0459: rusqlite 0.41) so it gates, in Checks.
- [x] Gate 2 and Native packaging run inside `CI` (pre-merge); Gate 2 reuses the release build.
- [x] Caching: rust-cache vs sccache measured (warm 22/30/59 s vs 92/136/204 s); toolchain
  cache; bun install cache; blobless clone.
- [x] Build once per OS (nextest archive, clippy as the rustc wrapper), shard tests by recorded
  timings (EMA, from main); every shard proves it ran exactly its assigned tests.
- [x] One pipeline per OS (`os.yml`): a matrix `needs` waited for every OS's build.
- [x] Fold small checks into one job that lists every failure (`tools/ci/checks.sh`).
- [x] Diff-based selection (`tools/ci/affected.ts`) narrows only the local pre-push hook;
  every reported run is full. Hide-a-change proof: run 47625395351 failed a change the selector
  missed; `READ_BY` now covers files tests read at run time (docs/ci.md).
- [x] TS: `bun check`, `bun fmt --check`, oxlint correctness/suspicious/perf as errors.
- [x] hk hooks: pre-commit (rustfmt + oxlint staged), pre-push (clippy on changed crates and
  dependents via `tools/ci/affected.ts`): 0.7 s warm, 1.5 s after a CLI edit.
- [x] Budgets per job: timeout-minutes plus `tools/ci/budget.sh`, checked by `budgets.ts`.
- [x] AGENTS.md: delete change-detector tests rule; two-week failure log (below).
- [x] Sol review: 3 rounds (gpt-6.2-sol); S6 corruption-prefix disputed, S7 deferred.
- [x] Final numbers: three consecutive green runs on 94b132a, 619-628 s push to last result
  (docs/ci.md, "Results"). Trail #106.
- [ ] 1-minute target not reachable on free runners: packager tests build the CLI clean in
  release (Windows upgrade group p95 615 s). Needs paid larger runners or a cached release
  build that the packaging tests may trust (a design change to what they prove).
- [ ] Follow-up (Sol S7): derive the packaging test's source fixture from `build::source_files`.

## Test failure log (2026-12-06 to 2026-12-20)

Every test failure fixed in these two weeks, classified (AGENTS.md): a caught regression
(the test found a real bug) or a change detector (the test pinned incidental detail).

| Date | Test | Class | Fix |
|---|---|---|---|
| 2026-12-06 | capture_upload.rs (Windows) | change detector | assumed a first upload beats the CLI's 2 s budget on any machine; now waits on completion, the budget is tested on its own |
| 2026-12-06 | packaging.rs `package_rejects_sources_that_differ_from_what_was_built` | change detector | its source copy omitted `.cargo/config.toml`, a build input since the node-core split |
| 2026-12-06 | Gate 2 `process/no-javelin-process-between-commands` (Windows reference) | change detector | counted any bun.exe; the reference model now runs under its own image name |
| 2026-12-06 | packaging smoke (main) | caught regression | the packager did not copy `crates/javelin-node-cloudflare`, a new workspace member |
| 2026-12-10 | Native packages (packager tests, reproducible build; all OSes, feat/vcs-core) | caught regression | the packager's source list lacked the six new local-core crates, so the copied tree named workspace members it did not hold; `source_files` and both test copies now list them |
| 2026-12-10 | Checks: cargo deny (feat/vcs-core) | caught regression | three new advisories on serde_json 1.0.154 (RUSTSEC-2026-0649, -0650, -0659) and yanked serde 1.0.229, published after main's last run; Cargo.lock moves to serde_json 1.0.157 and serde 1.0.230 |
| 2026-12-11 | javelin-sender offline-exit test (failed once for the reviewer: exit at 32.5 s, not 32.0 s) | caught regression | the sender could start an offline retry at its idle deadline, depending on backoff jitter, and then stay up for it; it now counts its reasons to stay before it dispatches |
| 2026-12-11 | javelin-capture kill test for the pending file (during development) | change detector | its marker parser expected `@@ready` on a line of its own; libtest prints the test name on the same line |
| 2026-12-11 | javelin-capture lock test (during development) | change detector | it modelled a killed drainer that still held its lock, which a dead process cannot do |
| 2026-12-11 | javelin-machine hibernate, narrow, trash and Update tests on Linux (20 in CI Linux Test 0, 28 on the VM) | caught regression | a process the kernel refuses to let its own user inspect (another user's, non-dumpable, or more capable) counted as unknown and so busy, and every Linux login runs some, so nothing was ever idle; fixed by the one `uninspected` rule (other users', then `37de16a`) |
| 2026-12-11 | javelin-machine trash, hibernation and scope scenarios on Windows (37 tests, CI) | neither: a test-scope bug | the scenarios ran where the feature refuses by design ("this platform lacks root-anchored moves"); they now run on Unix only and one Windows test checks the refusal (`a2b2c9f`); CI is green on that commit on all three systems |
| 2026-12-11 | javelin-machine recount-after-restart test on Windows (CI) | caught regression (open) | Windows reads no boot ID, so the budget is never recounted after a restart there; the test now runs where the boot ID is read and the gap is a listed follow-up, not fixed |
| 2026-12-11 | javelin-capture `a_file_rewritten_during_its_save_is_never_saved_torn` on Windows (CI) | caught regression (open) | without clones the read-between-two-stats fallback accepts a torn read when the timestamps do not move; being fixed on trail 152 |
| 2026-12-11 | javelin-capture FSEvents tests under machine load (local) | caught regression (open) | one write missed by a Clean read, and "cursor table busy" errors; being fixed on trail 154 |

## Merge rule for flaky tests (2026-10-28)

A trail may merge when its `github-actions` check is green and every local macOS failure also
reproduces on main. The flakes listed on 2026-10-28 (connection resets in `loopback.rs`,
`wire_auth.rs` and `wire_hidden.rs`, duplicate forwards in `outbox_replay.rs`, `attach.rs`'s
fake node, `Busy` in `native_object_access.rs`) were test bugs, fixed by trail 42. Still known:

- [x] `crates/javelin-cli/tests/capture_upload.rs` fails on Windows in 2 of 3 GitHub runs
  (2026-11-22, CI 44991865369 attempt 1 and 44995108497): the node logs `connection dropped:
  An established connection was aborted by the software in your host machine. (os error
  10053)` and the first capture stays `queued` instead of `uploaded` (lines 184, 302, 331).
  Until it is fixed, the Windows test step in `ci.yml` is `continue-on-error`; remove that
  with the fix. Lead (Sol, unconfirmed): the 2-second upload budget (`cli_stream.rs`); print
  the CLI's upload detail in the assertions and rerun on Windows with a larger
  `JAVELIN_UPLOAD_BUDGET_MS`.
- [ ] `crates/javelin-cli/tests/capture_upload.rs` failed once on Linux (Buildkite build 86 on
  `35f0905`, `feat/attached-publish`): an upload ran past the test's 2-second limit on the
  loaded runner. Give the wait a margin that holds on a loaded runner, or wait on the
  upload's completion instead of a clock.
- [ ] The `closed_url()` port reuse above.

## Daily workflow acceptance (2026-10-28)

- [x] GA's promise in one script: `crates/javelin-cli/tests/daily_workflow.rs` drives the real
  `javelin` and `javelin-node serve` processes with real tokens (owner signed in through
  `javelin control serve`, collaborator on a key the node trusts): import to World 1, request,
  comment, approve, revise (old approval stops counting), node restart with a queued Publish,
  conflict and recovery, `layer take` to a second device, every clone at the node's World with
  identical files. `tools/acceptance/daily-workflow.sh` is the same loop for any node URL;
  the test runs it too (Unix). Linked from `docs/cli.md`. Windows: not run.

Rough edges hit on the way. Fixed in this trail:

- [x] `javelin attach URL DIR` into a missing DIR failed with a bare `filesystem error`; it now
  makes the directory once the node has answered.
- [x] A revise after `layer take` moved the Layer away reported `missing_object` and told you to
  `layer refresh`; it now reports `layer_stale` with the `layer clone --checkpoint` that keeps
  the work.
- [x] A conflicting `request publish` said "the author revises the request over them" without
  saying how; it now names `sync`, a new Layer, and `request revise ID --revision N --layer NEW --operation OP`.
- [x] `history` and `check` took only a positional directory; they accept `--repo DIR` too.
- [x] `repo create` did not say how to serve the new self-hosted repository; it prints the
  `javelin-node serve` line and the attach URL.

Open:

- [x] No membership: the control plane serves repository tokens only to the creator and admin,
  and nothing grants a second person a role. Now `javelin member list|add|role|remove|invite`
  and `repo settings --required-approvals`; the daily test and script invite the collaborator
  with `member invite` and `login --invite`, with no file written by hand.
- [x] A serving `javelin-node` reads permissions and trusted keys only at start, so a role
  change needs a node restart. The node and the Durable Object now read them per request
  (`LiveGate`); a change decides the next request.
- [x] `javelin login` approved with the admin token signs the device in as principal `admin`; a
  second person needs the browser passkey page, and then still has no role (above). An invite
  makes the second person's account, and `control approve` from a signed-in device signs in
  their other devices.
- [ ] An invited account has no passkey: a device signs in through an invite or another of its
  devices only. Enrolling a passkey still needs the admin token or a passkey sign-in.
- [ ] The forge shows no members; showing them read-only waits for a members page.
- [ ] On macOS the loopback wire tests (`wire_frontier`, `wire_hidden`, `outbox_replay`) fail
  now and then with `ConnectionReset` / a duplicated forward, on main too (wire_frontier 1 in
  4 runs, outbox_replay 1 in 3, 2026-10-28), more often under load. The node logs `Broken pipe`
  on the same connection, so something resets it from outside the node; not diagnosed.
- [x] No direct Publish to the node from the CLI. `workspace publish` in an attached clone now
  publishes on the node (`PublishLayer` through the outbox, D7) when the caller is Maintain and
  the repository requires no approvals; otherwise the node answers `insufficient_role` or
  `review_required` (recorded outcomes, so a queued one never stalls) and the message names
  `request open`. The clone then follows the node and closes the Layer, so the local World
  never diverges. Evidence: `daily_workflow.rs`. Windows: not run.
  - [ ] A Layer the node has not seen from this clone cannot queue its direct Publish while the
    node is down (`node_unavailable`), as its captures cannot (`not_queued`): nothing names
    the node's revision 0 for it yet.
  - [ ] A closed Layer's local state reads `discarded`: the library has no "published on the
    node" state.
- [x] Import into an attached repository: `javelin adopt PROJECT --repo DIR --operation OP`
  arrives as one Publish under the same rules, into a World with no files yet.
- [x] Local World numbers and IDs differ between clones: every command in an attached clone
  (`history`, `workspace create|path`, `layer radar`, `checkpoint`, `sync`, Publish, requests)
  shows the node's numbers and IDs, and `--world N` takes the node's number. The map is each
  local World's own `attach-`/`sync-<number>-<id>` operation, written with the advance.
  `daily_workflow.rs` asserts two and three clones print the same numbers and IDs.
  - [ ] `history` lists only the Worlds a clone holds (one per attach or sync), not the node's
    whole history; `blame` in an attached clone still has no origins from the node.
- [x] `request show` marks every changed path `M`, added files included: the node's sparse
  changes do not say whether the base had the path. It now marks `A`, `M` and `D` (JSON
  `change`), reading the base's tree down to each path from local chunks or the node's `Get`,
  which serves only what the token may read; no new wire data. (trail: layer lifecycle)
- [x] A Layer whose request was published on the node stays active in the clone that opened it,
  with its directory. `layer radar` keeps listing it as a live Layer that would conflict. After
  `request publish`, and after a `sync` that sees the request published, every clone retires
  the Layers that proposed it (captured, discarded, directory trashed, history kept).
  (trail: layer lifecycle)
- [x] No way to move a Layer onto a newer World after a conflict. `layer refresh` follows only a
  node-side Stack; the author redoes the change in a new Layer by hand. `javelin layer update
  ID` merges the Layer's work onto the node's head as successor Layer `ID.2` (a Layer's base is
  immutable), writes text conflicts between markers, retires the old Layer, survives a crash at
  any step, and `request revise` follows the successor. The daily workflow test and script use
  it. (trail: layer lifecycle)
- [x] Queuing a Publish of someone else's request while the node is down needs `--base WORLD`,
  read from `request show` before the outage. The clone remembers each revision's base from
  `request show`, `request list` (`RequestSummary` now carries `base` on the wire) and `sync`.
  (trail: layer lifecycle)
- [ ] `layer take` works only for a Layer the node has seen, which today means one a request was
  opened from (see "Checkpoint upload on capture" above).
- [ ] The attach URL names the repository by its opaque ID (`repo_…`), not `acme/app`.
- [ ] A stale append stays listed under `outbox status` `stale` after its work was kept with
  `layer clone`; nothing clears it.

## Working rules

Working rules live in `AGENTS.md` (`CLAUDE.md` imports it). They supersede the older
draft-first and multi-round review instructions in the historical sections below.

- [x] Make `AGENTS.md` the single repo rule file for Codex and Claude Code, keeping only
  Javelin-specific rules that the global instruction files do not already cover.

## Resumed development and integration on 2026-10-16

Done for this integration pass means completed changes are merged in dependency
order, unfinished owners are active in their existing worktrees, and the default
branch contains checked working components. This does not establish GA.

- [x] Resume the six existing unfinished owners without duplicate threads.
- [ ] Merge the build plan and completed native dependency chain.
- [ ] Integrate other finished components with relevant checks.
- [ ] Complete whole-Layer Publish, then connect the local developer workflow.
  - [x] Make Publish incremental: snapshot prepare, short compare-and-swap write
    transaction, full validation only in `check` (write transaction 521 VM
    instructions at 1 and 1,000 prior Worlds; main took 16 ms → 611 ms under the lock).
  - [x] Store Worlds as changesets (`base(V+1)` = V + changeset) instead of full
    manifests (PR #47, format 6).

## Historical user pause for recalibration on 2026-10-15

The user explicitly requested stopping all work to review progress and the
development plan. This pause supersedes the continuation instructions and the
historical next actions below. Do not resume development, reviews, automatic
continuation or PR watchers without an explicit user instruction to resume.

Done for this pause means the scheduler is disabled, PR watchers are released,
workers and child reviews have stopped after necessary cleanup, and existing
code, evidence and draft PRs remain intact.

- [x] Disable the existing continuation schedule without deleting it.
- [x] Release all active implementation PR watchers and confirm the hub watcher is off.
- [x] Interrupt live implementation and review turns; notify the six unfinished
  owners to perform cleanup only and cancel their own resumable child tasks.
- [x] Confirm cleanup turns have ended and the remaining cloud run is stopped.
  All six unfinished owners acknowledged the pause with no active or pending
  turns. The project active-thread query contains only this hub, and GitHub
  reports no in-progress run after cancellation of `38739503224`.
- [x] Recalibrate with the user. The 2026-10-16 instructions simplify the PR flow
  and explicitly resume work with ready PR merges.

Verified components remain accepted only within their recorded scope. Twenty-one
marathon PRs, #3 through #23, are open drafts and unmerged at this pause.
The current product still lacks a complete local developer workflow and hosted
collaboration. Proposed next steps are discussion material, not authorization to
start more work.

## Definition of done

Javelin reaches GA when a developer can install a released build, create a project,
use ordinary tools in isolated Layers, recover history, and collaborate through
hosted Publish Requests. The supported platforms, recovery behavior, concurrency,
and installation paths must have reproducible verification on macOS, Linux, and
Windows. Public documentation
must describe the actual product and its limits. No runtime, storage, test, or user
workflow may invoke or interpret Git.

## Bootstrap the build

- [x] Recover the accepted design from the final and earlier grilling threads.
- [x] Confirm that earlier code may be replaced rather than preserved.
- [x] Open and link the hub's draft planning PR: [#3](https://github.com/Dhruv2mars/javelin/pull/3).
- [x] Record the accepted product contract and milestone verification gates in `docs/build-contract.md`.
- [x] Persist the latest working instructions in `AGENTS.md` and `RTK.md`.
- [x] Launch one local-core thread and one filesystem-verification thread.
- [x] Record their thread, branch, PR, and evidence links here.
- [x] Arrange hourly persistent hub continuation without duplicating active work.
- [x] Independently review this plan against the accepted design with `claude-opus-5-5`.
- [x] Strengthen the sparse-backend gate and record platform requirements from review.
- [x] Correct the platform decision's provenance: the review proposed the three-OS
  gate; the user explicitly chose "All three platforms for initial GA" in this
  hub on 2026-10-14, superseding the earlier Q61 macOS-first direction.

## Prove the local VCS

- [ ] Define native objects, World versions, Layers, checkpoints, and atomic Publish.
- [ ] Implement initialization, durable immutable snapshots, history, and restore.
- [x] Choose the Layer workspace approach with fresh measurements on all three
  OSes: plain directories cloned from an immutable World base, daemonless capture
  (`docs/workspace-approach.md`, gate 2 amended 2026-10-17).
- [ ] Implement clone-backed Layers: APFS directory clone, btrfs snapshot, per-file clone
  (XFS, ReFS) and a reported copy fallback, with deferred discard. See
  "Clone-backed Layers" under Current work.
- [x] Make per-call state validation incremental. `manifest_in` hashes every blob on
  each validated call, about 5 s at 100k files and 661 MB, and that dominates
  `workspace create`. The clone itself takes about 1.2 s. Done: commands validate only
  what they touch (docs/architecture.md, Validation scope); `workspace create` was the
  last command reaching full validation (`history()` for the head number) and now reads
  the head row.
- [ ] Capture automatically at every Javelin command and supplied agent lifecycle
  event, with generated operation IDs and the stat-cache racy-entry rule.
  - [x] Daemonless capture of plain Layer directories (`src/capture.rs`): stat cache,
    racy rule with per-entry trust, stable reads, atomic checksummed cache, generated
    idempotent operation IDs, and the `javelin checkpoint` lifecycle hook.
  - [x] Measure the real capture path at 100k files (`examples/capture_bench.rs`).
  - [x] Capture the clone-backed workspace first in every `layer` and `workspace`
    command that names a Layer; never capture over a Stack-produced head.
  - [x] Refresh a clone-backed directory from a Stack-produced head (`workspace refresh`
    three-way merges local edits; conflicts change nothing).
  - [x] Refresh refuses head paths that an ignored or case-aliased file occupies, flushes
    before the sync record moves, and lets `checkpoint` capture a synced stacked head.
  - [x] Refresh refuses head paths that alias each other on the volume (case or Unicode
    normalization, probed on the volume), applies head deletions before additions so a file
    can become a directory, syncs only directories that still exist, and a capture through a
    relative path to the workspace moves its sync record.
  - [x] Refresh discovers collisions caused by conflicting head writes before validating
    choices, so a local file blocking a head write resolves through either side, a tracked
    alias resolves through both spellings, and an explicit overwrite replaces an ignored file.
  - [x] Apply root `.javelinignore` rules (PR #36's `IgnoreRules`) to untracked paths.
  - [x] Make repository validation incremental: every call re-reads and re-hashes
    every blob of every World and checkpoint, so a 100k-file checkpoint commit costs
    seconds, not the scan (see docs/workspace-approach.md, "Capture latency"). Done: full
    validation runs only in `check`, `history` and `init` on an existing store.
- [x] Prove ordinary filesystem behavior for clone-backed Layers (gate 2).
  The proof (`tools/workspace-probe/gate2.mjs`, `.github/workflows/gate2.yml`, PRs #46 and #57)
  passes 34/34 with the real binary on APFS, btrfs, XFS, ext4 (copy fallback), NTFS and ReFS
  in run `39438052570` at `39653a6`. Windows capture now reads ChangeTime (PR #57), which
  closed the last failure, so `gate2-known-failures.json` is `{}`. Worlds are seeded
  through the library; `workspace publish` now exists, so the probe may switch to it.
- [x] Retire the macOS and Windows sparse-backend proof tracks (2026-10-17).
- [x] Retire the OverlayFS helper once clone-backed Layers reach parity (2026-10-18,
  PR `refactor/retire-overlayfs`). Clone-backed Layers are the only runtime.
- [x] Clone-backed `workspace publish`: capture, then Publish the whole Layer, with
  exact retries; refuses busy, uncertain or `behind` captures.
- [x] Publish from a workspace whose head came from Stack (after `workspace refresh`).
- [x] Reclaim a published Layer's directory; a successful Publish reclaims it, and recovery finishes interrupted reclaims.
- [x] Independently verify committed filesystem-probe controls and negative cases
  at `0f15db2`. This verifies the probe only, not a sparse Layer backend.
- [x] Rerun final probe source `bce352e`, including termination of a stalled external
  command group and rejection of hardlinked or FIFO report destinations.
- [ ] Implement Layer creation, cloning, checkpointing, discard, status, and diff.
- [x] Verify the bounded native Layer state API, immutable sparse checkpoints,
  reference clones, retained history and exact retries. Ordinary-path binding and
  automatic capture remain separate unchecked requirements.
- [x] Adopt existing non-Git project files through a Layer without accepting edits outside it. (PR #61)
- [x] Implement Stack, refresh, structural conflicts, and explicit resolution.
- [x] Bind supplied agent traces to immutable work, with missing-trace override.
- [x] Prove process concurrency, crash recovery, retries, and corruption detection.
- [ ] Build a real sample application using external agents and Javelin exclusively.
- [ ] Verify the complete workflow on each supported operating system.
- [x] Run native formatting, lint, test, and release-build checks on development
  GitHub Actions macOS, Linux, and Windows runners. Verify that the tested source
  matches the exact native PR #4 commit accepted by the hub at Gate 1. This does not verify product CI.
- [x] Verify the development CI scaffold setup on all three hosted OSes. This is
  infrastructure evidence only; the greeting-only test does not verify native VCS behavior.

## Prove hosting and collaboration

- [ ] Define the versioned provider-independent repository protocol.
- [ ] Implement repository authority, immutable transfers, and idempotent Publish.
- [ ] Provision one repository on the first provider with a simple creation flow.
- [ ] Implement identity, scoped credentials, applied permissions, and revocation.
- [ ] Implement author-owned immutable Publish Request revisions and exact approvals.
- [ ] Implement browser review, comments, checks, direct Publish, and reviewed Publish.
- [ ] Implement attach and independent forks with permitted inherited history.
- [ ] Verify public upstream contribution without requiring a hosted fork.
- [ ] Verify control-plane outage behavior and provider-outage local work.
- [ ] Resolve CI execution design and verify the accepted workflow syntax.
  - [x] Design written: `docs/ci-execution.md` (PR on `docs/ci-execution`), with examples in `docs/examples/ci/`.
  - [x] Hub confirms the dialect: GitHub Actions YAML (CI1, confirmed 2026-10-21). The contract accepts "CI workflow syntax compatibility" without naming one.
  - [x] Hub adds U17 (check ingestion and required-check gate) and U18 (validator) to the unit table.
  - [x] U17 check ingestion and required-check gate (`docs/ci-execution.md` §11, tests 1–15): `CheckReport` 0x60 and `CheckOutcome` 0x61, name-pattern tokens (`checks:report`), tree binding, required-check gate in `PublishLayer` and `PublishRequest`, `javelin check report`.
  - [x] `javelin check report --node URL` posts to a serving node over the wire with the
    reporter token (`JAVELIN_TOKEN`) as `Authorization: Bearer`; the node's gate checks it
    (`crates/javelin-cli/tests/wire_credentials.rs`, `crates/javelin-node/tests/wire_auth.rs`).
  - [x] U18 validator (`tools/ci-validate/`) passes examples 01–07, rejects 08–09 with the expected codes and rejects duplicate-key fixture 10. `validator_fixtures_match_readme` runs in the CI Rust job on all three OSes.
- [ ] Measure hot-repository contention, many repositories, transfer costs, and quotas.

## Deliver OSS GA

- [ ] Verify installation and upgrades from clean machines on supported platforms.
  - [x] Release workflow builds 5 targets, attests, and dry-runs on the branch (`release.yml`).
  - [x] Install scripts verify SHA-256 before writing; corrupted archive is refused.
  - [x] Clean-machine job per target: install previous build, seed repo, upgrade, reopen, smoke, no Git invoked.
  - [x] Windows `install.ps1` and PowerShell path verified on `windows-2025`.
  - [x] Tag-triggered pre-release publish: `v0.1.0-alpha.1` published 2026-10-21 with the user's go-ahead (5 targets, attested, clean-machine checked; fixes #83, #85).
- [ ] Publish tutorials, command reference, hosting setup, and recovery documentation.
- [x] Add contribution guidance, support policy, security reporting, and license checks
  (PR #56; `licenses.yml` run `39434261246` passed at `51fd153`). Private vulnerability
  reporting still needs enabling in repo settings.
- [ ] Verify security and correctness with appropriate checks and fix material defects.
- [ ] Set measured release limits and performance requirements before claiming scale.
- [ ] Commit fixed workload shapes and numeric pass/fail thresholds before the
  release acceptance measurements. Baselines alone cannot pass Gate 6.
- [ ] Run the full local and hosted acceptance suite against release artifacts.
- [ ] Publish versioned packages and release artifacts with checksums and provenance.
- [ ] Verify the public release as a new developer and record GA evidence.

## Current work

### Clone-backed Layers (feat/clone-layers)

Done means a Layer is a plain directory cloned from a sealed World base, with
the strategy found by trial and reported; discard is deferred and crash-safe;
collisions are rejected; and CI exercises APFS, btrfs, XFS, ext4, ReFS and NTFS.

- [x] `src/workspace.rs` and `src/workspace/clone.rs`: bases, the bounded cache,
  the lock, recovery, bounded trash, collision checks and per-OS clone primitives.
- [x] Measure the read-only base → writable Layer path on APFS. Choose directory
  `clonefile` with a root-only seal (`docs/workspace-approach.md`).
- [x] ReFS rule: always clone where copy-on-write exists, through `CopyFile`
  verified by shared clusters. Docs aligned with the contract.
- [x] CLI `workspace create|open|path|discard|publish|recover`.
- [x] Tests: tree equality, isolation, derived bases, checkpoint apply, discard and
  recovery, collisions, and exact data sharing (APFS private size, FIEMAP).
- [x] Local APFS, 100k files: warm clone 1.15–1.21 s, 0 bytes copied.
- [x] CI green on all six filesystems (run `39438057484` at `39653a6`, Workspace jobs apfs, ext4, xfs, btrfs, ntfs, refs).
- [x] Make the settled-scan capture test independent of wall-clock time: a slow Windows runner
  (run `39436475593`) passed the racy window before the second scan (PR #57).
- [x] Wire capture into every workspace and layer command, whichever of this PR
  and daemonless capture merges second (done in daemonless capture).

Detailed per-workstream logs were removed on 2026-10-17; merged PRs hold that
history. Current state is in `docs/architecture.md` and `docs/workspace-approach.md`.

### Workspace ignore rules (PR #36)

Done means the rebased PR exposes a pure matcher usable by clone-backed capture,
preserves tracked entries and private outputs, passes workspace checks and required
CI, and is merged.

- [x] Rebase onto main's structure and consolidate the nested checklist here.
- [x] Preserve bounded literal rules, current-checkpoint tracking and private bytes;
  retain capture/watch, Publish/rebind and recovery regressions.
- [x] Expose the platform-independent matcher and remove duplicated runtime/CLI test helpers.
- [x] Repair references to deleted evidence and documentation.
- [x] Pass local workspace formatting, warnings-denied Clippy and tests (212 passed,
  one ignored actor), with a validated failing Git shim and no invocation marker.

PR #36 tracks required CI, review handling and the final merge through T3 monitoring.

### Tree objects as derived data (feat/tree-objects)

Done means: World versions carry a derived Merkle root computed eagerly at
Publish in O(change x depth); directories are prolly trees with name-determined
chunk boundaries; snapshots, base derivation and conflict checks read trees, not
history; `check()` recomputes every root from changesets; a randomized test
proves history independence; differential tests match the flat-manifest
reference; the bench reports the required numbers; fmt, clippy (host and Linux
zig cross-check) and all tests pass; CI is green; the protocol moves to trees in
a stacked PR without the 65,536-entry cap.

- [x] `src/tree.rs`: canonical chunk encoding (`ObjectKind::Tree`), prolly
  chunking with a size-aware boundary rule (mean 2 KiB), incremental apply,
  lookup, walk, diff, tree intersections.
- [x] Format 7: `versions.tree`, version id covers the root, eager derivation in
  Publish (computed in prepare, written in the short transaction), `attempts.tree`.
- [x] Snapshots, Layer normalize/diff, compose and workspace bases read trees.
- [x] `check()`/`history()` recompute every root and verify chunk presence.
- [x] Tests (`tests/tree_objects.rs`): history independence over shuffled edits
  and random batches in 6,000-entry directories, differential snapshot, diff,
  lookup and intersection checks against flat snapshots, subtree skipping,
  refusals, corruption detection.
- [x] Bench at 100k and synthetic 1M files (`docs/architecture.md`, Measurements):
  1-file change 0.03 ms / 5.6 KB (100k) and 0.035 ms / 7.0 KB (1M); one edit in a
  50k-entry directory 6.5 KB; snapshot flat at 76–86 ms over 10–300 versions x
  1,000-file churn where format 6 grew to 176 ms; Publish unchanged at 14–15 ms.
- [x] Docs (`architecture.md`).
- [x] Stacked PR: protocol v2 on trees. Have/want by hash, pruned at any
  chunk the receiver holds (a stored chunk implies its closure); root-down fetch
  with sparse prefix fetch; per-object bounds (`MAX_TREE`, `MAX_BLOB`,
  `MAX_OBJECTS`) replace `MAX_ENTRIES`; Publish of a tree root verifies the
  changed part and canonical form (`advance_to_tree`). A 70,000-entry snapshot
  transfers and publishes.

## Git 3.0 roadmap, accepted 2026-10-18

The user accepted the Git 3.0 direction (`docs/git3-direction.md`): online-first
and outage-tolerant, Bonsai changesets with derived trees, storage split by
primitive, one rolling base, and no local kernel VFS. These items are in
dependency order. Each is done when its PR is merged with the checks it names.

- [x] Changeset World (shipped as format 6): O(change) Publish and shallow hot-path
  validation (PR #47).
- [x] Record the Git 3.0 decision and amend the contract and workspace docs (PR #45).
- [x] Storage benchmark, blob files vs SQLite (PR #50; APFS no-go): apply the go/no-go
  criterion recorded in `docs/git3-direction.md`.
- [x] Tree objects as derived data: Merkle trees with prolly chunking, then the
  protocol on trees, which drops the 65,536-entry `MAX_ENTRIES` cap (PRs #51 and #52;
  measurements in `docs/architecture.md`).
- [x] Rolling base: one base per repository per machine, advanced in place under
  a short lock; Layer create is lock, clone, unlock.
  - [ ] Measure rewinding a Layer far behind the base (reverse changeset, O(distance)) at 100k files; add a bound or a cold fallback if it is slow.
  - [ ] Process-kill tests for an advance and a reclaim; the current tests seed partial state instead of killing a process.
- [x] Collision radar (PR #48, format 8 after #51).
- [x] Trace blame (PR #49, format 8 on main after #48).
  - Evidence: checkpoint provenance
    from `JAVELIN_*`/flags, per-path attribution through Publish into `blame`,
    `javelin blame PATH [--lines]`, rebuilt and compared by `check()`. Evidence:
    multi-Layer, multi-session, rename, conflict-then-resolve, clone and Stack tests;
    path blame 0.015 ms flat, line blame 63 ms at 1,000 versions of a 1,000-line file.
  - [ ] Follow-up: a cross-platform `layer publish` CLI for clone-backed Layers
    (Publish is library-only off Linux, so CLI blame needs it end to end).
- [ ] Online pieces: attach, streaming checkpoints, server-side compose, outage
  queue and replay, and the World log (one ordering point per repository since
  `docs/direction.md`, 2026-10-26).
  Note 2026-10-20: decisions D1, D2, D5 and D23 are recorded in `docs/online-design.md`
  section 7; Free-plan limits stay unverified until U13.
- [ ] Later, not GA: optional `javelin mount` (FUSE, lazy fetch) for cloud agent
  runners and Linux CI.

## GA hub plan, started 2026-10-20

The user asked for every remaining phase at full power. The GA hub thread runs
owner threads on `claude-haiku-5-5` (high effort) on Claude, one PR per thread and worktree, and
merges green PRs in dependency order. Delegates and computer use are Haiku.
A 30-minute continuation runs in the hub.

Wave 1, done:
- [x] Finish the storage benchmark with the Linux verdicts (#50).
- [x] Rebase and land tree objects (#51), then protocol v2 on trees (#52); fetch
  validation (#69).
- [x] Windows ChangeTime in the stat cache: gate 2 34/34 on all six filesystems (#57).
- [x] OSS hygiene: CONTRIBUTING, SECURITY, SUPPORT, cargo-deny license check (#56);
  private vulnerability reporting enabled.
- [x] `docs/online-design.md`: online and hosting design, PR-sized units, open decisions
  (#58, decisions #60; CI execution design #59).

Wave 2, commissioned 2026-10-20 after #51 merged (radar and blame; rolling base and
reclaim; Stack-head refresh and Publish; robustness proofs):
- [x] Rebase collision radar (#48) and trace blame (#49) onto main as format 8.
- [x] Rolling base: one base per repository per machine; Layer create is lock, clone, unlock
  (#66).
- [x] Refresh a clone-backed directory from a Stack-produced head, then Publish from it.
- [x] Reclaim a published Layer's directory (#66).
- [x] Process concurrency, crash recovery, retries and corruption proofs.

Wave 3, after wave 2:
- [x] Stack, refresh, structural conflicts and explicit resolution end to end.
- [x] Adopt existing non-Git project files through a Layer. (PR #61)
- [x] Bind agent traces to immutable work, with a missing-trace override (#68).
- [ ] Online units from `docs/online-design.md`, in its order.
  - [x] U1 protocol v2 hosting messages (#67)
  - [x] U2 node core: file-backed World log, loopback transport, idempotent PublishLayer.
  - [x] U4 attach: `.javelin/attach.json` written last, full fetch into the rolling base, refusal on local World history.
  - [x] U5 streaming checkpoints: captures upload changes and blobs, `LayerAppend` appends them with idempotent replay and stale refusal, `LayerHead` reads the node head (`crates/javelin-node/tests/checkpoints.rs`).
  - [x] U6 server-side Stack and refresh from head: `LayerStack` on the node with the local engine and limits (golden test pinned), conflicts and `merge_limit` refusals that write nothing, stale `target_head` then retry, checkpoint `Get`, `javelin layer refresh` (`crates/javelin-node/tests/stack.rs`, `crates/javelin-cli/tests/layer_refresh.rs`).
  - [x] U3 client outbox: checksummed append-only journal, replay in journal order, fault-injection proxy against the loopback node.
  - [x] U7 scoped tokens, applied permissions, epochs and revocation on the node
    (`javelin-identity`, `javelin-node` auth gate, test keys). Authenticated control-plane
    pushes remain open.
  - [x] Tokens on the wire: every `POST /v2/r/{repo}` carries `Authorization: Bearer`, and the
    node's server decides every message at its gate, loaded from the node directory
    (`keys.json`, `permissions.json`); anonymous callers read public repositories only (D24).
    The CLI caches repository tokens and refreshes them with the device refresh token through
    the control plane; `javelin outbox replay` never sends a write without one. The control
    plane serves an HTTP API (`javelin control serve`) that `JAVELIN_CONTROL_URL` selects.
  - [x] U12 World log in one Durable Object: commit transaction on workerd (50 publishers, kill inside and after commit); deployed-object checks and replication re-check moved to U13.
  - [x] U9 author-owned revisions and exact approvals: `PublishRequest`, the node review
    partition (`review.rs`), tree IDs in collaboration.
  - [x] U13 Cloudflare managed node: Free-plan limits cited (unverified items marked), TypeScript Worker and Durable Object (wasm fallback, D23), `repo create --provider cloudflare` on workerd; deployed-only checks pending (`tools/node-cloudflare/README.md`).
  - [x] U13 deployed: `javelin-node` runs on the Workers Free plan at
    `https://javelin-node.dhruv-sharma10102005.workers.dev` with `NODE_ADMIN_TOKEN` as a secret;
    conformance (2 passed), `repo create --provider cloudflare`, and the acceptance `target_*`
    tests (5 verified, 7 not verified, 0 failed) against it; the U12 spike on a deployed object
    (14 of 14); every unverified Free-plan row settled by docs or `bun run probe`
    (`tools/node-cloudflare/README.md`).
  - [ ] Move the World-log commit path, objects, Layers and review into the Cloudflare node
    (today it serves provision, permissions and state only).
  - [ ] Run the Rust node core on Cloudflare via wasm: split `javelin-core` and a store trait out
    of the root crate (sketch in `tools/node-cloudflare/README.md`).
  - [x] U13 S1 follow-up: a `Provisioning` retry with another `--provider` or `--node-url` is refused as `operation_id_reused`; the reserved record stores both (`javelin-control` `NodeTarget`).
  - [x] U10 restricted agent traces (`javelin-node` trace store: D25 visibility, Maintain-only
    restriction, wire fetch guard, `missing_agent_trace` node tests).
  - [x] U8 control plane minimum: admin-token bootstrap, device-code API, CLI login, repo create
    (`javelin-control`, in-process and file-backed; applied-permission push to the self-hosted
    node; no passkeys, which are U8b).
  - [x] U11 forks with inherited history (`javelin-node` fork: log copy to N with source IDs,
    object copy into the fork's store, `fork_of` provenance, traces omitted with a marker unless
    the forker is Maintain; `javelin-control` fork op, in-process node; wire pull deferred).
  - [x] U8b passkey sign-in for device approval: WebAuthn enrollment and sign-in (webauthn-rs,
    software-authenticator tests), browser approval page over loopback HTTP, no email (D5).
  - [x] U14 hosted acceptance suite (`tests/hosted_acceptance/`, `tools/acceptance/run.ts`):
    contract gate 4 and the outage matrix against the self-hosted node and control plane, with
    browser device approval over HTTP; the `target_*` tests against a node URL (the Worker on
    workerd by default, a deployed node later); a failing `git` stand-in with a positive control
    and a marker check. Assertions only a deployed node or an unbuilt piece can prove report
    NOT VERIFIED with the reason. Product gaps found, each with an ignored failing `gap_*` test:
    - [x] Control plane unreachable is `control_plane_unavailable`, in process (an unopenable
      control directory) and over HTTP (`RemoteControl`, `JAVELIN_CONTROL_URL`); `gap_*` test
      un-ignored.
    - [x] A node answering HTTP 5xx, or not answering, is `node_unavailable`; `gap_*` test
      un-ignored.
    - [x] The client outbox transport (`NodeTransport`, `javelin outbox replay`) carries the
      credential and refreshes it at the control plane; gate 4's distinct outcomes are VERIFIED
      end to end with the CLI (`tests/hosted_acceptance/outages.rs`).
    - [ ] `cargo deny` checks only the root package (not `--workspace`), so the member crates'
      licenses are unchecked: BSD-3-Clause (`ed25519-dalek`), ISC (`ring`, `rustls-webpki`) and
      MPL-2.0 (`crypto-glue`, via `webauthn-rs`) are linked into `javelin-control` today.
  - [x] Forge first read-only pages (`apps/forge/`): repo home with README, file view (text
    highlighted, binary notice), history with attribution and changed-path counts, version
    diff against its parent. The browser reads the node directly over protocol v2 through one
    shared TypeScript codec (`packages/protocol/`); new read message `Attribution` 0x44; CORS on
    the self-hosted node for read messages only, writes from a browser origin refused. `bun test`
    runs against a real seeded `javelin-node serve`; CI job `Forge / self-hosted node`.
    - [ ] Control-plane lookup of `owner/repo` → node (today `?node=&repository=` or
      `forge.config.json`), and the Worker that serves `dist/`.
- [x] Release packaging and clean-machine installs on three OSes (#62).
- [ ] Docs.
- [ ] Sample application built with external agents and Javelin only; GA acceptance.

## Post-hoc review of #48 and #52 on main

- [x] Review #48 (radar) and #52 (protocol v2 trees) on main: Opus 5.5 fallback review, after Sol (Codex, Codex-swayu) was unavailable. No radar defects.
- [x] #52 tree work bound: a few KB of shared-subtree chunks can name 2^k files. Accepted by decision; documented in docs/architecture.md Known limits.
- [x] Follow-up: fetch verifies the server's tree root against the version ID chain, and caps named paths for an untrusted server.
  - [x] Trust anchor: let the caller store a verified version and verify only later versions incrementally.
    `fetch` takes an `Anchor`; cost is flat in history length (`tests/anchor.rs`). No
    Merkle mountain range: reasoning in docs/architecture.md, Fetch.
