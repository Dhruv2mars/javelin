# Javelin VCS architecture (javelin-cli)

This is the version-control half of Javelin: the `javelin` CLI and what it needs from the repo's node. The forge (javelin.codes) and the node's internals have their own rounds (section 15). This describes the final product, used by thousands of developers, not today's code.

## 1. Goals and boundaries

### Goals
- **Machine footprint first.** Cut the CPU, memory and disk a developer machine spends running 100 (and up to 1,000) agents, each in its own isolated Layer. Every design choice is measured against this first.
- **Online is the normal case.** Design for it. Move work from the machine to the node wherever that makes the machine lighter and faster. Offline edge cases do not shape the main path.
- **Offline never stops development.** When the machine or the node is offline, saves stay on the machine and Publish goes out when the connection returns.
- **Performance, scalability and reliability** at agent scale. It never goes wrong, even at maximum scale or in odd edge cases. Slowdown and mixing Layers are both unacceptable.
- **Novel where owning the whole stack allows it** (CLI, node, forge), but every idea stays simple to run, with nothing running that the owner can't see.

### Boundaries
- Javelin is VCS plus hosting. It never runs, schedules or orchestrates agents, and it is not an IDE.
- Javelin runs no managed hosting. Each repo's node is self-hosted by the owner, primarily on their Cloudflare account (Workers, Durable Objects, R2, D1, Containers).
- Nothing comes from Git or GitHub. There are no Git primitives.
- The developer's machine runs no FUSE or virtual-filesystem mount, no kernel extension and no always-on process. On Linux, Javelin creates one real XFS volume once (section 4). Everything Javelin starts follows the process rule in section 3.
- Javelin starts no per-Layer processes. Language servers, watchers and dev servers are outside its scope; Javelin reports machine pressure and hibernates idle Layers.
- Javelin never runs builds. It runs a package install only when an agent asked for one, through the install wrappers (section 5).

### Why 100 worktrees hammer a Mac, and the answer to each
| Cost today | Javelin |
|---|---|
| Disk: N full checkouts | Copy-on-write clones of one shared base copy. Zero bytes copied. A full Layer still has one folder entry per path, the same as a checkout; scoped Layers cut entries |
| Disk and entries: N × node_modules (often 300k entries each) | One read-only dependency tree per key, machine-wide. A Layer holds about 1-2k links |
| CPU and network: N × install | Verified archive packs on the node; each key installs once per machine, and later Layers relink in milliseconds |
| CPU: N × build and test | Remote build cache on the node with single-flight, plus one local cache folder per tool per machine |
| CPU: build tools without Git | `javelin changed --packages` narrows what Turborepo and Nx build; `javelin hash` serves scripts and test runners. Turborepo and Nx still hash files themselves, and that cost is measured, not claimed as removed |
| CPU: N × VCS scans | No scans on the hot path: exact paths from hooks, one change-journal reader per volume, stat scans only where needed and capped |
| CPU and memory: N × search over full copies | `javelin search` reads the shared base copy once for all Layers, plus each Layer's changed files |
| Disk flush storms | Each checkpoint flushes its own Layer log (about 2 flushes per second across 100 agents). Saves between checkpoints never flush |
| Spotlight, Time Machine | Javelin's root is excluded |
| Memory: resident VCS processes | None per Layer; one short-lived sender per machine |
| Memory: language servers, dev servers | Outside Javelin's scope; machine pressure reported; idle Layers hibernate |

## 2. Core model

### World and versions
- **The World** is the repo: an ordered, immutable line of versions. Its one ordering point is the repo's node. The CLI talks to the node directly.
- **A version** holds:
  - its number;
  - the root tree;
  - the previous version's hash;
  - the source Layer and the publisher;
  - session records;
  - the change list (path, new content hash or delete, mode);
  - the action ID;
  - a check-status field (empty until CI is designed).
- **Version hash:** covers the whole record: the previous hash, number, publisher, source Layer, action ID, the change list with content hashes, and the hashes of the session records. A node that rewrites history is caught, and a version is valid the moment it is ordered.
- **Root tree:** derived from the previous root plus the change list, built strictly in order, and verifiable by anyone. A Layer can start from a version whose tree isn't built yet: the client applies the change list to the previous tree itself.
- New Layers default to the latest version. Once checks exist, the owner can switch the default to the latest passing version.
- History is never rewritten. Revert and restore always make a new version or a new save.

### Identity and hashes
- **File:** named by the SHA-256 of its bytes and stored once. Files over about 4 MB are split into chunks of about 1 MB by content-defined chunking.
- **Folder:** an immutable tree node named by its hash. Large directories are split, prolly-tree style. One file change rewrites only its ancestors (about 20 records in a 1M-file repo), and diff skips equal subtrees.
- Hashes are verified on every read and every transfer.

### Layer
- A Layer is an isolated folder that looks like an ordinary directory to every tool.
- **Truth = base version + append-only save log.** The folder on disk is a disposable cache of that truth.
- **ID:** random 128-bit, generated by the client.
- **Ownership:** a parent agent owns a Layer. Its subagents share it unless the parent asks for a child Layer.
- **One writer:** each upload carries the expected log position on the node. A second device appending to the same Layer gets `layer_diverged`, so a log never forks silently.

### Save log
- Each record is (path, new content or delete, mode), with a length and a checksum.
- Content is written before anything points to it.
- A torn tail found on open is cut off at the last good checksum.
- A held save (section 7) gets no log position until it is released.

### Checkpoint
- A position in the log, made automatically at each turn end and session end, and before Stack, Update and Publish.
- It completes only when capture is complete and the Layer's log has had a full local flush (sections 7 and 8).

### Session record
- The agent's native transcript, appended in chunks and linked to the saves it produced. Secrets are redacted at capture.
- Session records are captured with the work. A missing record warns, and an override is allowed.

## 3. Where each job runs
| Node (one per repo, self-hosted) | Machine |
|---|---|
| The World and Publish (the single serial step) | The files tools touch |
| Every Layer's save log and content | Hashing changed files |
| Conflict checks and the collision radar | Sending batches (one sender per machine) |
| Diff, history and blame | Local search over the shared base plus each Layer's changes |
| Code search and a symbol index per version (for paths not on disk) | Building each dependency key once per machine |
| Session records | Capture: hooks, the journal reader, scans |
| Archive packs | |
| The remote build cache with single-flight | |
| Check results keyed by tree (CI round) | |
| Derived data: root trees, history, blame and search indexes | |

**Processes on the machine.** The rule: nothing runs when no one is working, no process holds state that isn't on disk (except rebuildable speed-ups such as the Linux watcher's coverage, whose loss costs one scan), and any process can be killed at any moment with no loss. One on-demand worker is allowed, and there is no always-on process:
- **The sender:** one per machine, the on-demand worker. It starts on the first save, a Layer create, the first admitted clone, scan or build, a non-empty trash or a non-empty send queue, and exits after 30 s with nothing to do. This is the one list of start reasons. With 100 agents working it runs the whole time, and that is expected. It does uploads, spare clones, the trash queue, the Linux watcher and queue drains (sections 4, 7, 8 and 10).
- **The pending-capture finisher:** the checkpoint's own process, detached so it outlives the hook (section 7).
- **Install wrappers:** short programs that run only when an agent runs an install command (section 5).
- **The OS retry job:** the OS starts `javelin sync` only while Publishes or unsent logs are queued, and it exits when they are sent (section 10). While a sender runs, it waits on the sender's lock without using CPU.
- **The journal reader** is not a process of its own: it runs inside whichever hook, checkpoint or command process is active.
- **No separate deleters:** every delete goes through the trash queue, which the sender empties (section 4).
- **`javelin watch`** (optional): a foreground live watcher for people who want one.

## 4. Machine layout and budget

### Layout per machine, per repo
- **Local store:** content fetched from the node, plus versions already published.
  - Read-mostly. It is written only by fetch and after Publish, through one short transaction per batch. The hot save path never writes to it.
  - It is a cache with a size cap, evicting the least recently used first. Never evicted: live Layers' logs, and every pinned base and scope (below).
- **Base copy:** a read-only, materialized folder of a recent version.
  - It moves forward rarely. The new base is built beside the old one (clone, apply the change lists, verify by hash), then swapped in by rename under an intent record, so a create never clones a half-moved base.
  - The old base is removed once no create is using it.
- **Shared base index:** one per base version (path, hash, size, mode). It is immutable, memory-mapped and shared by every Layer on that base.
- **Per Layer:**
  - the Layer record (ID, base, recorded scope, dependency key);
  - a log segment holding its save records and new bytes;
  - its own index: only its changed paths plus the stat data of its clone, compacted whenever the log doubles. Per-Layer index memory is proportional to the Layer's changes;
  - a local-only stash, never uploaded (ignored and local files while hibernated, held saves, copies displaced by recovery);
  - the folder, which is optional.
- **Dependency store and warm store:** section 5.
- **Pins:** every existing Layer, hibernated or not, pins its base version in the local store; a sparse Layer also pins its scope content. Content is shared by hash, so a pin costs only what differs between versions. Pins stay until the Layer moves to a new base or is closed.
- Everything sits on one volume, so clones are free where the volume can clone. The Layers root is excluded from Spotlight and Time Machine, and `.metadata_never_index` is set on it.
- **Local files:** the repo config can list local files (such as .env) that are copied from a per-machine source into every new Layer. Agents get them without anyone committing secrets.

### Filesystem support matrix
| Volume | Layers | Create cost |
|---|---|---|
| APFS (macOS) | Full or sparse | Clone, no data copied |
| btrfs; XFS with reflink (Linux) | Full or sparse | Clone, no data copied |
| ext4, overlayfs, tmpfs, network disks | Sparse only, real copy, budget a tenth of the clone budget | Bytes of the scope |
| ReFS / Dev Drive (Windows, later tier) | Full or sparse | Block clone |
| NTFS (Windows, later tier) | Sparse only, real copy | Bytes of the scope |

- **Javelin makes its own cloning volume.** ext4 is the default disk on nearly every Linux machine, so it can't be a degraded tier. `javelin setup` runs once with sudo, like installing Docker. It creates a fully preallocated image file on the existing disk (a size chosen at setup, grown later with `javelin setup --grow`), formats it XFS with reflink, and mounts it at the Javelin root through a systemd mount unit. The loop device uses direct I/O, so file pages aren't cached twice. Preallocation means the host disk filling up can never take space the volume already owns, so XFS can't fail underneath the Layers. That holds on hosts that keep the image's blocks private (ext4, XFS); on a copy-on-write host (btrfs) setup puts the image in its own no-copy-on-write subvolume, which snapshots of the parent don't include, and doctor checks it has no shared extents (only a deliberate snapshot of that subvolume could share them; doctor then says to use a partition), and on ZFS setup uses a fully reserved zvol (refreservation=auto, checked at setup, after growth and by doctor). A dedicated partition works everywhere. This is a real filesystem, not a virtual one: tools see ordinary files.
- **Safety:** every Javelin process checks that the expected volume is mounted (device ID and a marker file) before writing, so nothing lands on the bare folder underneath. The budget's free disk is the volume's free space minus a reserve. At the reserve, saves and admissions refuse with `disk_full`. `javelin doctor` checks the mount, direct I/O, the helper and lingering.
- Only where setup can't run (containers without root, network disks) does the sparse-only tier apply. `javelin doctor` and the first `layer create` on a volume report the tier.
- macOS and Linux come first. On Windows, atomic replace uses ReplaceFileW and SetFileInformationByHandle with POSIX rename semantics, and capture uses the USN journal.

### Creating a Layer
- **Local first.** The client generates the Layer ID, writes the Layer record under an intent record and starts materializing. The sender registers the Layer with the node. Create returns in under 50 ms and works offline, from cached and pinned versions.
- **Materializing:** a copy-on-write clone of the base copy (APFS clonefile, Linux reflink), then the normal Update path to the target version. No file data is copied. A full 100k-file Layer materializes in about 1.2 s on APFS. On Linux XFS, `cp --reflink` took 2.2 s for 110k entries on a 4-core VM, and 4 in parallel took 4.9 s, so cloning looks metadata-bound there. The Linux ready target is set from measurement (open measurements).
- A half-made Layer is finished or removed on the next command.
- **Materialization limit:** concurrent clones are capped by the adaptive limits below (starting at 4). Further creates wait their turn; each still returns its ID in under 50 ms.
- **Spare clones:** the sender keeps 2 ready clones of the current base and refills them after use, so a create claims one by rename in milliseconds. They absorb the first few creates of a burst and count against the budget.
- **Waiting:** only the agent's session-start hook waits, and only for its own Layer. If waiting would exceed the agent tool's hook timeout, the hook returns "materializing, ready in about N s" as context, and the next hook or Javelin command waits only for what remains.
- **Lazy Layers** (opt-in, `--lazy`): the Layer is registered and nothing is materialized until the first Javelin command or shell command in it. For review, planning and question-answering agents that read through `javelin show` and `javelin search`.

### The budget
- Folder entries, not bytes, are the true ceiling. A Layer costs its scope, its dependency links, its warm build folders and its stash. The dependency store and the warm store count too.
- **Per-machine budget** of materialized entries, with a default derived from free disk and RAM, measured and then set per machine: about 10-20M entries on a typical 32 GB Mac.
- **Capacity, stated honestly:**
  - about 100 full Layers of a 100k-file repo with shared dependency trees (10M entries, no file data copied; clone metadata costs an estimated 0.7 KB per entry, about 7.5 GB for 100 full Layers on Linux XFS, counted in the budget and the default image size);
  - repos that fall back to private dependency trees (section 5): about 25-50 full Layers on a 32 GB Mac;
  - thousands of Layers can exist hibernated or lazy; sparse Layers raise the count;
  - private trees changed since their clean baseline keep the Layer materialized, so fallback repos hibernate less;
  - Python repos: a stashed .venv keeps its entries while the Layer exists, so hibernation frees less there. Status suggests marking the environment disposable when that is safe;
  - on non-cloning volumes the numbers are smaller and stated.
- **Admission:** the budget is checked before every operation Javelin controls that adds entries, not only at create: a private install by the wrapper, a store build, reopen, and widen. Temporary trees and folders in the trash queue count until they are gone.
  - **Reservations are atomic:** each operation reserves its entries in one machine-wide reservation record, under a short lock, before creating anything. Two installs therefore can't spend the same headroom.
  - **Every store build is treated as unknown size,** since linking and lifecycle scripts create entries no pack can predict. Builds run in build slots (below).
  - **Estimate:** a build reserves the size of the Layer's current tree (or the most recent tree for the repo) plus 20%. With no such tree, it reserves the lockfile's package count times the measured average entries per package.
  - **Build slots:** the number of builds running at once follows the adaptive limits below, starting at a quarter of the cores (at least 1). Builds of different keys run side by side. So 20 agents each adding a different package don't wait in a single line.
  - **Build headroom:** each slot carries its own slack, about 500k entries by default and set per machine from measurement. Slots live in the budget record with the reservations: granting a slot reserves its estimate and its slack in one update, and promotion or cleanup releases them. Two slots can't open on the same slack, and no other admission can spend it. A running build's temporary tree can therefore overshoot its estimate without passing the budget.
  - **Same key:** a wrapper whose key is already building holds no slot. It waits on the key lock, then re-checks the key and links. If the key is still missing (the builder failed), it releases the key lock and starts over as a builder. A builder takes a slot, then only tries the key lock; if it is held, it gives the slot back and waits as above. Only the builder holds a slot.
  - **Stuck groups:** after the package manager exits, the wrapper waits up to 60 s for the rest of its process group, then kills the group, so a lingering lifecycle process can't hold a slot forever. If the wrapper itself died, the sender (or the next taker of the budget lock) kills a group whose leader, the package manager, has exited.
  - **Enforcement at promotion** (store builds): when the package manager exits, the wrapper counts the temporary tree. If it outgrew its reservation, the pressure order below runs first (spare clones, unlinked trees, warm folders, hibernation). Then the reservation is extended if there is room. Otherwise the tree is discarded and the operation returns `budget_exceeded`. A discarded `add`, `remove` or `update` leaves the Layer's manifest and lockfile unchanged.
  - **What the budget guarantees:** the budget is an admission and promotion limit. While a build works, its temporary tree can overrun its estimate. The build headroom absorbs that in the normal case, and the overrun is settled at promotion. Javelin doesn't stop a package manager mid-run.
  - **Slots cover every wrapper run** of a real package manager: store builds and slow-path private installs (including `rebuild`). A queued wrapper holds no slot and no headroom. A waiting wrapper prints what it is waiting on (repo, key, and how long the running builds have taken).
  - **Lock order:** the budget lock is short and never held while waiting. A builder takes a slot (one budget-record update), then tries the key lock, then re-checks the key. Pressure relief and trash waits run holding no budget lock. Eviction during pressure relief only tries other keys' locks and skips any that are held, so holding one key lock can't deadlock. If promotion must wait for the trash to free space, the builder keeps its slot, reservation and key lock while it waits; nothing on the drain or eviction path waits on a key lock, so this can't deadlock. Before promotion it re-checks the key and the budget.
  - **Writers must exit:** promotion counts the tree only after every process in the build's group has exited, the same condition as crash cleanup. Before promotion and before any delete, Javelin also re-runs the open-file check on the tree, which catches a lifecycle script that left the group. A detached process that reopens a file after the freeze hits a read-only tree and fails loudly. The limits for root, and how Javelin handles them, are under Freezing (section 5).
  - **Private installs are never staging:** a slow-path install writes a Layer's own private tree. Cleanup never deletes it. After a crash, its reservation is released after a recount, and the tree stays charged as part of the Layer.
  - **Build ownership:** the wrapper runs the real package manager in its own process group (its own session), and the build slot and reservation belong to that group, not to the wrapper alone. Each reservation records the wrapper's and the group leader's process IDs and start times, and the boot ID, so a reused process ID can't keep a dead reservation alive.
  - **Stale reservations:** a reservation is stale only when the wrapper and every process in its group are gone, so cleanup can't trash a build the wrapper is still promoting. Until then its build slot and reservation stay held, even if the wrapper itself was killed. Once the group has exited, the next taker of the budget lock, for any key, converts the reservation into a charge on the leftover temporary tree and moves it to the trash queue. The entries stay charged until the delete finishes. A leftover tree is never resumed, only deleted. If the wrapper died after publishing the key, so no unpublished build folder is left, the reservation is released after a recount.
- **Under pressure, in order:**
  1. spare clones are dropped;
  2. unlinked dependency trees are evicted, least recently used first;
  3. warm build folders are dropped;
  4. the least recently used Layers hibernate.
- The warm store is evicted least recently used first when it exceeds its share of the budget. A stash is never evicted while its Layer exists; at close it moves to the recovery folder (Trash queue, below).
- If nothing can be freed, the admitted operation refuses with `budget_exceeded` and names the Layers to close.

### Adaptive limits
- Concurrent clones, full scans and build slots are set by load, not by fixed numbers. The hook path is never limited.
- **Probe:** while any work runs, the sender times a small fixed probe every few seconds: a stat, a small write and a flush in the Javelin root.
- **Rule:** each limit starts at its default (clones 4, scans 2, builds a quarter of the cores). It grows by one after a quiet minute, while the probe's p99 stays under half its target and there is free CPU. The target is the larger of 2x the idle value and 50 ms, since on a measured 4-core Linux VM even one clone raises the probe's p99 from under 1 ms to about 15 ms. It halves when the p99 passes that target, at most once per 10 s, never below 1. A halving never stops running work; it only holds back new work.
- Each limit has a ceiling: the core count, and for builds the free build headroom. The idle baseline is taken by `javelin hooks install`, `javelin setup` and `javelin doctor`, but only when no admitted work or open turn exists; otherwise they keep the stored value and say so. With none stored, the 50 ms floor alone is the target until an idle run records one. An idle doctor run is the reset. The limits and the baseline live in a small limits file. With no sender running, the last stored limits apply.
### Trash queue
- **Nothing is deleted in place.** Hibernation, store eviction, warm-folder drops, spare clones, old base copies, closed Layers and leftover or discarded build trees all rename the doomed folder into the trash folder of its volume (one per volume). The rename is atomic and instant.
- **Each item has a record:** one item and one record per operation (a hibernation, an Update's displaced files, a narrow, a close, an eviction), never per file. The record holds kind, Layer ID, entry count, source and trash paths, the source folder's identity (device and inode), the key for evictions, and the path-to-hash list of files the byte check covers. It is written and flushed before the rename. After the rename both folders are flushed and the record is marked "moved" and flushed, before any draining.
- **File-set items** (Update and Stack displaced files, narrow): the operation's intent lists every path before the first move. The operation's own recovery finishes or undoes the moves, then marks the record "moved"; only then can the item drain. Trash recovery leaves an unmoved file-set record to it.
- **Recovery** of a folder record not marked "moved" (evictions follow section 5, Store eviction): if the trash path holds a folder with the recorded identity, the record is marked "moved" and drained. Otherwise, if the source still has the recorded identity, the rename is redone, so a folder rebuilt at the same path is never trashed. Only when neither path has it is the record retired. A "moved" record drains its trash folder, then is retired. A folder with no record is never deleted, only reported.
- **One drainer:** the sender deletes items one at a time. On macOS it runs at IOPOL_THROTTLE. On Linux, where deletes are metadata writes that I/O classes barely slow, it deletes in small batches and pauses while the load probe is over its target. The trash folder is the queue, so a killed delete resumes on its own. Measured on a 4-core Linux VM, 8 parallel deletes of 110k entries each put the probe's p99 at 29 ms, and the same deletes queued one at a time in the idle I/O class at 41 ms, so the idle class gave no gain; the queue's value there is accounting, resuming and the pause-on-probe rule, not raw speed.
- **Accounting:** an item's entries stay charged until they are unlinked, and are credited as they go. Status shows the trash in one place.
- **Under pressure:** when an admission is waiting on space the trash holds, the drainer stops pausing until enough is freed. Waits on the trash never hold the budget lock.
- **Byte check (one rule everywhere):** Javelin never discards a file on stat evidence alone. Any file removed or replaced on the grounds that its bytes are held elsewhere (hibernation, narrow, close, the file an Update or Stack swap displaces, a private dependency tree matching its baseline, tracked files inside disposable folders) goes to the trash with its expected hash. The drainer hashes it before deleting, once no process has it open for writing or mapped; a mismatch goes to the stash. Reads are uncached (F_NOCACHE on macOS, O_DIRECT on Linux; a buffered read that drops its pages afterward where O_DIRECT isn't supported), so the check doesn't evict hot pages. It runs at low priority, off any hook path.
- **Mismatches** (only for items whose record carries a path-to-hash list; evictions, spare clones, old bases and build trees are deleted unchecked): any covered file whose stat or hash no longer matches, or a file in the item with no entry (except inside disposable build and cache folders, where only tracked files are checked), is moved to that Layer's stash under the Layer's save lock and reported. If the Layer was reopened and the path is taken, the file is kept as a recovery copy beside it, never overwritten, and status shows it. **Close** refuses up front while any file in the Layer is open for writing or mapped. It asks the sender to drain that Layer's trash item next and waits for it. The close intent records a recovery destination: mismatches from every outstanding trash item of that Layer, and its stash, go to a machine recovery folder, and close returns its path. Copies of configured local files that still match their machine source are deleted, not kept. The recovery folder counts against the budget, shows in status, is kept 7 days, and `javelin recovered clear` empties it. No wait on the trash (close, reopen, widen, a private install) holds a Layer's save lock, since the drainer may need it.
- **Frozen trees:** eviction lifts only the top folder's rename block. The drainer unfreezes each folder as it deletes it, so no recursive unfreeze runs.
- Any Javelin invocation starts the sender when a trash folder isn't empty.
### Hibernation
A Layer folder exists only while needed.
- **Eligible** only if all of these hold:
  - no open session turn;
  - no unsaved work, every save has had a full local flush, and the node holds all of the Layer's saves;
  - no process has its working directory, an open file or a writable memory mapping inside it (checked through the OS process, open-file and mapping lists);
  - nothing in it was written in the last 15 minutes;
  - its dependency tree is a shared link, absent, or a private tree that matches its clean baseline (rule 3 below).
- **Rule:** hibernation deletes three kinds of content and stashes everything else:
  1. files whose exact bytes the log or the base already holds;
  2. reproducible build and cache output: declared warm build folders, plus every folder on the "unambiguous dependency and cache folders" list in section 7 (except node_modules, governed by item 3, and Python environments, handled below) (.next, .nuxt, .svelte-kit, .turbo, target next to a Cargo.toml, `__pycache__`, .gradle, DerivedData, .zig-cache), plus node_modules/.cache inside a linked tree, declared warm or not. Python environments (.venv, venv) are outside the shared-dependency design and count against the budget while live. At hibernation they are stashed by default, because a lockfile can't restore hand-patched or extra local installs. They are deleted only when the repo config marks them disposable, and then reopen's context says "Python environment removed, run your sync command";
  3. reproducible dependency trees. A link to a shared tree is just removed. A private tree is deleted only if it exactly matches its clean baseline (section 5): the same set of paths, and the same stats and content hashes for every file. Known tool-cache folders inside it (node_modules/.cache, node_modules/.vite and the like) are left out of the comparison and deleted as cache. If anything was added, changed or deleted since, the tree is kept and the Layer is not eligible for hibernation. Status says why and suggests a clean reinstall (for example `npm ci`) to restore a baseline. The kept tree stays charged to the Layer.
  - Everything else goes to the stash first: other ignored files, local files, held files, files changed inside per-package clones (thawed or config-listed private packages), and anything the scan finds changed. Status counts the stash against capacity.
  - A Layer holding a real node_modules with no clean baseline (a bypassed install, or a slow-path install that crashed before recording one) counts as "no wrapper built it" and is not eligible for hibernation until it is reinstalled through the wrapper or shared with `javelin deps share`. Status says why.
  - Reopen re-clones warm folders from the warm store. It leaves deleted cache folders and dependency trees absent: a shared tree is relinked if it still exists, otherwise the hook context says "dependencies evicted, run install".
  - Stashed changes to thawed packages are reapplied by the wrapper once the agent's install has linked the tree: it thaws those packages again and puts the files back. If the package version changed, the files stay in the stash and are reported.
- **Order:**
  1. Take the Layer's save lock.
  2. Rename the folder aside atomically, and at once create the stub folder with its marker at the original path. Anything written to the original path after this lands in the stub and is kept.
  3. Run a full scan of the renamed folder and save what changed.
  4. Flush the log. If the scan saved anything, the Layer wasn't idle: abort (swap the folder back with the stub, as in step 5) and retry later.
  5. Re-run the open-file, writable-mapping and working-directory check on the renamed folder. If anything is live, swap the real folder back with the stub (atomic swap), reconcile in whatever landed in the stub as unsaved work, and abort.
  6. Move into the stash every file the rule above doesn't allow deleting.
  7. Move the rest to the trash queue, with the index the scan just wrote. The drainer removes a file only if its stat and hash still match that index entry; a mismatch goes to the stash instead (Trash queue, above).
  8. The stub holds the marker file `.javelin-hibernated`, which says how to reopen.
- The Layer's local log stays: it is small and is needed offline.
- **Reopen** is triggered by `javelin layer open`, by the agent's session-start hook when its working directory is a stub, or by any Javelin command run inside the stub. It rebuilds the folder from base + log, puts the stash back, re-clones warm build folders from the warm store, then reconciles in any non-marker file a tool or editor wrote into the stub, as unsaved work. Without a daemon there is no other trigger; the marker tells humans what to do.
- Reopen from the session-start hook can take up to about 2 s and is exempt from the 30 ms hook budget.

### Sparse Layers and the scope contract
- **Which Layers are sparse:**
  - A declared scope, or a computed scope whose first build passed, can be used at any repo size.
  - Below 100k entries, full is the default when the repo declares no scope.
  - Above 100k entries, the default is sparse, using the repo's declared scope or a computed closure whose first build passed.
  - When the machine budget allows, a full Layer is always available with `--full`.
  - On non-cloning volumes, Layers are sparse only.
- **Computed closure:** the task's paths plus a build closure the node computes from the workspace graph (package.json workspaces, Cargo members, Go modules, tsconfig references). It always adds every root-level file and every ancestor folder's config files. If a generator or build in a computed scope fails on a missing path, Javelin offers `javelin widen` with that path.
- **Recorded scope:** a sparse Layer records its materialized scope as a set of path prefixes. Reconcile infers deletions only inside the scope; a tracked path outside it is "not materialized", never "deleted".
- **Widen and narrow** change the recorded scope atomically with the folder.
  - `javelin widen <path>` adds folders.
  - Narrowing runs a reconcile first and refuses for paths with unsaved, held or changed content. Narrowed-away files go through the trash with the byte check.
- **A write outside the scope** is captured as a normal save against the base, and the scope widens to include that path automatically. A generator's new `generated/schema.ts` is saved and conflict-checked like any edit.
- **Offline:** reopen and widen work within pinned content. Widening outside it waits for the node and says so.
- **Agents are never misled silently:**
  - A sparse Layer holds a visible marker file at its root.
  - `javelin ls`, `search` and `show` answer for the whole repo from the node, and their output says "sparse: N paths not on disk".
  - Shell, search and file-read hooks add context, such as "sparse: 41,200 paths not on disk; node index shows 3 more matches for this pattern". Hooks never replace a tool's output, and nothing depends on hooks seeing every read.

## 5. Dependencies and build output
Dependency and build folders are not versioned (for new paths they are ignored or held, section 7). They are the largest machine cost, so each is built once and shared read-only.

### Shared dependency trees
- One read-only tree per key, machine-wide, linked into each Layer.
- **Import mode is forced to clone or copy, never hard link,** in store builds and private installs: pnpm packageImportMethod=clone-or-copy; bun's clonefile backend on macOS and copyfile on Linux, where its default is hard links; yarn nmMode=classic (never hardlinks-global); npm extracts copies. A frozen tree therefore never shares an inode with a writable package-manager cache. In store builds the wrapper also forces pnpm's global virtual store off, whatever the repo's config says.
- **One rule for npm, pnpm, yarn (node-modules linker) and bun:**
  1. The wrapper builds the tree once per key with the real package manager (pnpm's own isolated layout, with its .pnpm folder inside the tree; the hoisted layout for the others). It freezes the tree read-only in the machine store.
  2. Each Layer's node_modules is a real folder holding one symlink per top-level package into the frozen tree, plus the Layer's own workspace links, plus a `.bin` folder with one link per executable the package manager would expose there. The same applies to each workspace's own node_modules and `.bin`, so `npm run build` finds `tsc` and `vite` as usual. About 1-2k entries, not 300k.
  3. Dependencies resolve inside the frozen tree because Node follows real paths.
  If a repo's packages need peer resolution back into workspace packages, that repo falls back to a private tree per Layer (a clean install, as on the slow path), and status says so.
- **Archives only:** Yarn Plug'n'Play and unknown package managers share verified archives only, with a private tree per Layer. `deps.share = "archives"` makes any repo archives-only.
- **Links are safe only into read-only stores:** links into a read-only, hash-verified store are allowed; hard links into a writable store never are.

### The dependency key
The key is a hash of:
- the lockfile;
- every package.json manifest in the repo;
- patch files (`patches/`, `.yarn/patches`, pnpm patchedDependencies);
- package-manager config (.npmrc, .yarnrc.yml, bunfig.toml, pnpm-workspace.yaml settings);
- install-script and trustedDependencies fields from every package.json;
- install inputs the repo knowingly passes (for example `SHARP_IGNORE_GLOBAL_LIBVIPS` or build flags), declared in the repo config;
- OS, OS version, architecture, and the Node and package-manager versions;
- a native toolchain fingerprint (C compiler, Python, node-gyp versions) whenever the tree has native builds;
- a per-machine generation number. `javelin deps refresh` and a host-library mismatch bump it, so a rebuild always lands under a new key and never touches a frozen tree other Layers link. The old tree ages out through normal unlinked eviction.

A patch change or a manifest change is therefore a new key.

### Store builds
- **Isolated build folder:** every store tree is built in a temporary store folder, named by key plus a random suffix. It holds only copies of the manifests, lockfile, patch files and package-manager config. No Layer path exists inside it, so install scripts can't read a Layer's workspace files.
- **Environment:** Layer-specific variables are stripped. PATH points to the toolchain and CI=1 is set. The real HOME is kept, and the package manager's auth and registry variables (npm/yarn/pnpm/bun tokens, NPM_CONFIG_*, SSH_AUTH_SOCK for git dependencies) pass through unkeyed, since they are machine-level and the same for every Layer. Browser-downloading packages (Puppeteer, Playwright, Cypress) use their normal caches under the real HOME.
- **Always the full tree:** the store build ignores pruning flags and settings (--omit=dev, --production, NODE_ENV=production). One Layer's flags never decide what 99 others get.
- **Always clean:** every new key is built clean from the archive pack, or from the registry for the first install anywhere. No tree is ever cloned from another tree, so nothing in a tree can point into a donor that eviction later deletes. Adding one package costs a full link from local archives (seconds of CPU, measured in the gate), not a full download.
- **Generation is per machine:** one host change, such as a Homebrew upgrade, invalidates every key in every repo on that machine. That is accepted: rebuilds are local, come from packs, and happen on the next install in each Layer.
- **Order:** build, check, freeze, publish.
  - **Check:** the package manager exits 0, and every lockfile entry that applies to this OS and architecture is present at the right version. Optional packages for other platforms are expected to be absent. Integrity is checked on archives at fetch time.
  - **Freeze** (below), then the open-file check, then record the content hash, then publish. A process that opens a file for writing after the check meets a frozen tree, with the limits stated under Freezing.
  - **Publish by pointer:** the tree becomes visible under its key only when Javelin atomically creates the key's pointer (a symlink, by rename) to the build folder. Layers link straight to the build folder, not through the pointer. The build folder itself never moves, so absolute paths baked in at build time (pnpm bin shims, some native builds) stay valid. Frozen trees are immutable from then on.
- **Per-key lock:** a build holds the key's lock. Other Layers that need the same key wait on the lock, then link. A leftover temporary folder is never resumed: once its process group has exited it is charged and moved to the trash queue, as in section 4, so a killed build is invisible. A key only ever points at a complete tree.
- **Determinism:** the isolated folder, the stripped environment and the full key carry the claim that a shared tree is correct for every Layer on that machine. Installed trees never leave the machine (packs carry archives only), and every Layer on one machine sees the same host libraries, so reuse across those Layers is as correct as one normal node_modules on that machine.

### Install wrappers
- `javelin env` puts thin wrappers first on the Layer's PATH, covering the whole binaries: npm, npx, yarn, pnpm, bun, bunx and corepack-provided shims. It also registers them with version managers where they allow it (mise, volta, and nvm through a post-use hook).
- A wrapper is a short program that runs only when the agent runs that command. Commands that don't install pass straight through. install, ci, add, remove, uninstall, update, rebuild, dedupe and bare yarn go through the store or private paths below.
- **Fast path (relink):** only plain `install` and `ci`, with no options that change what gets installed or run, and only when the full key (manifests included) already exists. The wrapper relinks the Layer's node_modules (one symlink per top-level package, the workspace links and the `.bin` links) under the per-key lock, in milliseconds, then runs the same per-Layer lifecycle steps as a fresh install (the repo's own postinstall and prepare), and exits. `npm ci` therefore never deletes and rewrites 300k entries, and workspace setup such as generated files still happens in every Layer.
- **New key, plain install or ci:** the wrapper runs a store build under the key's lock, links the Layer and releases the lock. A manifest changed without the lockfile is a new key, so the real package manager runs in the temporary store folder and reports its own error (for example npm ci's lockfile mismatch).
- **add, remove, update, dedupe:** run the real package manager in a fresh build folder in the store and never take the fast path. The manifest and lockfile edits land in the Layer.
  - Under the resulting key's lock: if a complete tree for that key already exists (the Layer's own, or one another Layer built), the build folder is discarded and the Layer is linked to the existing tree.
  - Otherwise the build goes through check, freeze and publish under that key, and the Layer is linked to it. A Layer whose node_modules was absent, for example after reopen following eviction, therefore always ends with a usable tree.
- **rebuild** works on packages already installed, and a frozen tree is immutable. On a Layer that already holds a private tree, it runs in place on that tree, keeping the agent's local changes. On a shared link it returns `deps_shared` and names `javelin deps private`, which gives the Layer a private tree to rebuild. With node_modules absent (after eviction, for example), it returns `deps_missing` and names the install command.
- **Precedence:** the fast path and add, remove, update and dedupe link a shared tree only when the Layer's node_modules is a link folder or absent. If the Layer already holds a private tree, or the repo uses the private-tree fallback or archives-only, these commands run in the Layer's private tree instead.
- **Slow path (private tree):** pruning (--omit, --production, NODE_ENV=production), script policy (--ignore-scripts), alternative lockfile handling and any unrecognized option. The wrapper replaces the Layer's link folder with a real node_modules and runs the real command there as a clean install from local archives; it never clones a frozen tree and never touches the store. Status reports it. A private install is the agent's own tree, so it isn't staged or discarded: it is admitted on an estimate, and if it outgrows it, the result is kept and the overage is charged. The pressure order runs, and while the machine stays over budget the next admitted operation is refused.
- **Clean baseline:** the wrapper records the path set and stat snapshot of a private tree at the moment a clean install into an empty tree completes, then hashes each file at low priority, checking that its stat is unchanged before and after hashing, and that no process has a file in the tree open for writing or mapped from install completion through the end of hashing. Any difference means the tree has no clean baseline. Until hashing finishes the tree has none. The drainer's byte check then compares against these hashes, so a matching tree is read once at discard, not twice. Commands that run in place on a private tree (install, add, remove, update, dedupe, rebuild) never refresh it, so the last clean baseline stays. Hibernation deletes a private tree only when it matches that baseline exactly (section 4). A tree with no clean baseline falls under the no-snapshot rule.
- **Escape hatch:** `JAVELIN_DEPS=private` or `javelin deps private` runs the real command into a private folder. Status reports it, since it costs entries.
- **pnpm** is wrapped like the others and follows the same store-build path. Its global virtual store mode is not used, since pnpm would then write into a shared location that Layers link before Javelin has verified or frozen it.

### Patches, lifecycle scripts and private packages
- **Store time:** known patch tools, recognized by name, run once during the store build, before the freeze: patch-package, the package managers' native patching (pnpm patchedDependencies, bun patchedDependencies) and yarn patch: protocols. The patch files are in the key, so the patched tree is the tree for that key. Per Layer, the wrapper turns patch-package into a no-op that only checks the frozen tree matches the patches.
- **Per Layer:** every other repo lifecycle script (the repo's root and workspace postinstall and prepare) runs per Layer after linking, writing into the Layer, not the store. The repo config can mark a script store-time.
- **Loud failures:** a permission error inside node_modules during a per-Layer script makes the hook offer a one-line config fix: mark the package private, or the script store-time. The error is never silent.
- **Private packages:** the repo config lists packages that are always private copy-on-write clones per Layer, because they write into themselves. The defaults are @prisma/client and .prisma, plus anything a hook sees fail with a permission error inside node_modules (offered as the one-line fix).
- **`javelin deps thaw <package>`** gives the Layer a private writable clone of that one package, for an agent that must patch a dependency.
- Private packages and thaw apply to one package only when the lockfile shows no package in the frozen tree depends on it (for example, @prisma/client is required by the repo's own code, not by other dependencies). Otherwise the Layer gets a private tree (a clean install, as on the slow path), counted against the budget, and status says "private dependency tree: N entries".

### Freezing
- Files and directories are made non-writable. On macOS the build folder also gets an ACL that denies writes, deletes and renames; on Linux it is chmod'd recursively. When the wrapper runs as root, which can bypass chmod and ACLs, it also sets the immutable flag (chattr +i on Linux, chflags uchg on macOS), or the repo falls back to private trees. The trash drainer clears the flag as it deletes (section 4). Default Docker containers usually lack the capability the flag needs, so root in a container usually means private trees, and `javelin doctor` reports that with the capacity it implies.
- **Freeze scope:** the whole published build folder is frozen: every file and every directory, including the folders that hold package entries, `.pnpm`, `.bin` and shims. On macOS the ACL makes a frozen tree proof against renames, removals and replacements even by a same-user process. On Linux the recursive chmod guards against accidents, since the same user could undo it, and `javelin doctor`'s hash check is the backstop. The trash drainer lifts the freeze folder by folder as it deletes (section 4). The store root and the key index (the pointers) live outside the build folders and stay writable, so the wrappers can add trees under new keys.
- Every tree is frozen before its key becomes visible (build, check, freeze, publish). No Layer ever links a tree that isn't frozen.
- After that, a `sed -i` inside node_modules fails with a permission error (for root, through the immutable flag), and the hook adds context naming `javelin deps thaw <package>`.
- `javelin doctor` verifies the store and every frozen tree against their recorded hashes.

### Native packages and host libraries
- When a store tree is built, Javelin records the host shared libraries each native module links, with path and hash, read from the module's load commands (otool -L or ldd). Only libraries that exist on disk at build time are recorded. macOS system libraries in the dyld shared cache are covered by the OS version in the key.
- Each relink checks those files by stat. A change bumps the generation number (so the key changes), and the next install builds a fresh tree under that new key. The cost is a few stats per native module.
- This record is the first thing to drop if the plan needs trimming.
- `javelin deps refresh` bumps the generation and rebuilds under the new key. `javelin doctor` flags native modules that fail to load.

### Archive packs
- The first machine anywhere to install a key uploads a pack to the node. Every other machine downloads it instead of re-resolving and re-downloading from the registry.
- A pack holds only the package archives (tarballs) named in the lockfile. Linking and install scripts never travel; they run locally, once per machine, per key.
- On upload, the node checks every archive against the lockfile's integrity hash (npm/pnpm/bun/yarn integrity fields, Cargo.lock checksums) and rejects any mismatch. The client checks again on download.
- Packs are write-once per key (lockfile hash, OS, architecture, toolchain); a second upload under the same key is refused.
- A modified package can't enter through a pack: it would have to match the lockfile's integrity hash, and the lockfile is reviewed source that goes through Publish.
- Lockfile entries without an integrity hash are left out of the pack and fetched normally on each machine: git, file and link dependencies, old yarn v1 entries without integrity, and Cargo git dependencies.

### Real trees found in a Layer
- Hooks never link or replace a Layer's node_modules. A shared tree is linked in exactly these cases:
  - by the install wrapper on the fast path;
  - by the install wrapper after any store build that produces a new key (plain install or ci with a new key, or add, remove, update or dedupe, linked to a new or existing tree for the resulting key);
  - by `javelin deps share`, on request;
  - by reopen after hibernation, which restores the Layer's existing link only if its key's tree still exists in the store.
- A real tree (from a bypassed install, for example) stays until the agent or owner runs `javelin deps share` (build, check, freeze, publish, relink). Until then status reports "private dependency tree: N entries".

### Store eviction
- The dependency store has caps in both entries and bytes, inside the machine budget.
- "Unlinked" is read from Layer records, which name each Layer's key, never from a scan. Online, a hibernated Layer does not count as linking its tree, so 1,000 hibernated Layers don't pin every key. Reopen relinks the tree if it still exists. If it was evicted, reopen leaves node_modules absent, and the hook context says "dependencies evicted, run install". The agent's install then goes through the wrapper as usual, usually from the archive pack. Reopen never runs an install. Unlinked trees are evicted least recently used first (section 4 gives the order), and none is kept longer than 7 days unlinked.
- Eviction tries the per-key lock (skipping the key if it is held) and re-checks that no Layer record links the key. It writes the trash record (which names the key) first, then removes the key's pointer, then moves the build folder to the trash queue. Recovery, under the key lock: if the pointer still names this folder and a Layer record links the key, the record is retired and the tree kept, with its top-folder rename block restored; otherwise the pointer is removed if it names this folder, and the folder goes to the trash. Recovering an unmoved eviction record only tries the key lock and skips the record while it is held; an item already marked "moved" drains with no key lock. A builder that takes a key lock first finishes any unmoved eviction record for that key. Linking checks the key under the same lock.
- Offline, trees named by any existing Layer, hibernated ones included, are never evicted.

### Tools that reject outside links
- Some bundlers refuse node_modules links that point outside their project root. Turbopack (the default in Next 16) is confirmed (vercel/next.js#88335), and Vite's server.fs.allow is related. Javelin keeps a list of known tools.
- `javelin env` uses each tool's documented options for extra project roots. On Turbopack, all repos use turbopackAdditionalRoots.
- If that fails, or a first build fails with a known outside-link error, that repo falls back to a private tree per Layer (a clean install, as on the slow path). Status says so, the hook adds context, and the repo's capacity is stated (about 25-50 full Layers on a 32 GB Mac).

### Warm build folders
- Build output (target, .next, dist caches) gets warm folders, on cloning volumes only. On non-cloning volumes they are off.
- The repo config lists the folders and their key files: the lockfile plus the toolchain version.
- **Donor:** a Layer whose tree equals its base version, so its build output matches unedited sources. Its folders are frozen read-only in a per-machine warm store under the key.
- New Layers with a matching key get a private copy-on-write clone. It costs entries but no bytes, is counted against the budget, and is writable, so builds behave normally and never touch the shared copy.
- **Dropping under pressure** skips any Layer with a build running (a process with its working directory or open files inside the folder) or a save in the last 5 minutes.
- **Rust:**
  - Registry crates stay warm. A workspace's own crates rebuild per Layer, since their output depends on that Layer's source, and a Layer's target grows real bytes as it builds them.
  - The Rust disk target is set from measurement and kept out of the 5x disk claim.
  - `javelin env` sets CARGO_INCREMENTAL=0, which sccache needs anyway.

### Machine-wide caches
`javelin env` points every tool's local cache at one folder per tool per machine, not one per Layer: pnpm's content-addressed store, bun's install cache, sccache, the Cargo registry cache, and Turborepo and Nx local caches.

## 6. Compute dedupe

### Remote build cache on the node
- Turborepo and Nx remote cache, the Bazel remote cache API, an S3-compatible endpoint for sccache, and the Gradle build cache. Stored in the owner's R2.
- **Namespaces and trust:**
  - Writes go to a per-device namespace. Every Layer on one machine shares it for reads and writes: the owner's agents on the owner's machine are one trust domain, like the machine-wide local cache folder. So 100 Layers on one Mac compile each target once.
  - A device reads its own namespace plus the repo's shared namespace.
  - The shared namespace is written only by a trusted builder, which the CI round defines. Until then, sharing across developers is off by default, and the owner can allow chosen devices by hand.
  - A buggy or prompt-injected agent can therefore poison only its own machine's cache.
  - Artifacts are signed (Turborepo signing on) and checked by hash on read.
- **Single-flight:**
  - A miss on a key another client claimed within the last few seconds is held until the artifact arrives.
  - `javelin env` raises each tool's remote-cache client timeout where the tool allows it (Turborepo, Nx, the Bazel remote timeout, the sccache request timeout) to cover the expected build time. A hold never outlasts the waiting client's timeout (25 s against Turborepo's default 30 s).
  - **Claim deadline:** the 90th percentile of the repo's recent claim-to-upload durations times 1.5, with a 2-minute floor and a 5-minute hard cap. Cache clients send nothing while they build, so claims are not renewed.
  - If the claimant fails, dies or misses its deadline, or a waiter's timeout can't be raised, waiters are released one at a time: the first one released claims the key and builds, and the rest stay held on the new claim. Requests the node still holds are never all released at once. A client whose own timeout fires sees a miss and may build, and the gate reports those duplicates per cache adapter.
  - A target is compiled once across 100 Layers. Targets longer than the deadline compile a few times, which is accepted and reported.
- **Rust, stated plainly:**
  - sccache needs `SCCACHE_BASEDIRS` for hits across Layer paths, and `javelin env` sets it.
  - sccache doesn't cache bin, proc-macro or incremental crates.
  - The CPU win for Rust is measured, not promised.
- **Check results keyed by tree:** reserved for the CI round.

### `javelin env`
One command prints and applies the per-Layer environment:
- the install wrappers on PATH;
- machine-wide local cache folders and remote-cache endpoints, with raised client timeouts;
- `SCCACHE_BASEDIRS` and `CARGO_INCREMENTAL=0`;
- tool root options for bundlers that reject outside links;
- the search-tool ignore file (below).

### `javelin changed` and `javelin hash`
- Turborepo and Nx have no plug-in point for an outside hasher, so they hash files themselves. That cost is measured and not claimed as removed.
- `javelin changed --since <version>` returns the changed paths. With `--packages` it prints the affected workspace packages in the form `turbo --filter` and `nx --projects` accept.
- `javelin hash <path> --closure` returns the tree hash of a folder or file set, for scripts and test runners.
- Both answer from data Javelin already holds, in microseconds.

### Git-dependent tool features and their replacement
| Feature | Javelin replacement |
|---|---|
| Changed-file test selection, affected-package detection | `javelin changed --since` (`--packages`) |
| Build version stamps | `javelin version --json` |
| Input hashing in scripts and test runners | `javelin hash` |

The proof gate checks each one.

### Search-tool ignores (`.ignore`)
- ripgrep and fd honor .gitignore only inside a Git repo, but always read `.ignore`. `javelin env` writes a `.ignore` at the Layer root from `.javelinignore` plus the warm and dependency folders, so agents' searches skip target, .next and node_modules.
- That `.ignore` is excluded from capture, so it is never published.
- If the repo tracks its own `.ignore`, Javelin leaves it alone and points ripgrep at a Javelin-owned ignore file outside the Layer instead (`RIPGREP_CONFIG_PATH` with `--ignore-file`).

## 7. Capture
Capture finds changes without an always-on process. Hooks only speed things up; correctness comes from the scans before Publish, Stack and Update.

### Hooks
- **Edit and write tools:** the hook passes the exact paths. Cost: those files only.
- **Shell commands, hand edits, unknown agents:** the hook asks the change journal what changed, but only if it answers within the hook budget. Otherwise (the journal is slow, reports dropped events, or a Linux watcher isn't covering the Layer) the hook only marks the Layer "dirty since T" and returns.
- **Hook budget:** p95 under 30 ms. A hook never scans and never blocks the agent.
- **Save lock:** a per-Layer file lock serializes saves from subagents that share a Layer. It is never held across network I/O. A hook that can't get it within 5 ms appends its paths to the Layer's pending file and returns. Every lock taker drains that file when it gets the lock, and again before releasing it.
- **Open turns:** a turn counts as open only while its session's process (ID plus start time) is alive, everywhere: hibernation, the sibling warning and the sender's lifetime. A crashed session never pins a Layer.
- **Session attribution** is best effort. If another session in the same Layer has an open turn, Publish warns with `sibling_turn_open`, so it doesn't ship a sibling's half-done work. `--force-open` overrides.

### Journal reader and per-Layer cursors
- **One reader per volume, one cursor per Layer.** On macOS the reader reads the volume's FSEvents history from a saved event ID. FSEvents and the Windows USN journal keep history while no program runs.
- The reader reads from the oldest cursor among live Layers on that volume and routes changed paths to Layers by path prefix, so one read serves every Layer.
- Each read routes paths to every live Layer and advances every cursor it covers, so a checkpoint never replays from the idlest Layer's cursor.
- A Layer's cursor moves only once that Layer has processed its paths or durably marked them dirty, so one Layer can never skip another's changes.
- An event flagged must-scan-subfolders (FSEvents coalescing) makes Javelin rescan that folder.

### Linux watcher
- Most agent fleets run on Linux, so Linux needs a real change source, not a scan at every checkpoint. Linux keeps no change history while no program runs, so the watcher lives inside the sender. It runs only on the volume `javelin setup` creates, never on a user's own disk. Setup probes the kernel for the features below (folder handle and name reporting, rename events); without them Linux uses the scan.
- **The helper:** `javelin setup` installs a tiny helper, executable only by the Javelin group, that takes no arguments and acts only on the filesystem named in a root-owned config, after checking its device ID. It opens a notify-only fanotify filesystem mark (FAN_MARK_FILESYSTEM) reporting folder handle and name, with a bounded queue sized at setup. It hands the mark to the sender, then stays as the sender's child with only the right to turn a folder handle on that one filesystem into a path. It exits with the sender.
- **Paths:** the sender keeps a handle-to-folder cache, filled by the helper and by handle entries that checkpoint scans record with `name_to_handle_at` and hand over. Events under the store, the trash, build folders, spare clones, uncovered Layers and ignored folders that hold no base path are dropped once resolved. A move of a folder reconciles the moved subtree at both its old and new place, and drops every cached entry under the old path before later events are routed. A handle that fails as stale (its folder was deleted) is dropped, since the deletion is reported on the surviving parent. Any other unresolvable handle starts a new watch generation, so no scan spanning it can certify coverage. Scan-supplied handle entries are cached only after the sender checks that the handle still resolves to that path. Handle entries are freed when a Layer hibernates or closes.
- **Reading:** a dedicated thread reads events and never waits on uploads or deletes, and it touches a heartbeat file. A queue overflow ends coverage for every Layer on the volume. Any Javelin invocation that finds the heartbeat stale for 30 s kills the sender. Both cost one scan per Layer on next use.
- **Coverage:** each sender start is a new watch generation. The mark is in place before any scan. A Layer becomes covered through its checkpoint's own fallback scan. The checkpoint writes an opening sentinel in the Layer's control folder; from the moment the sender routes it, the sender keeps that Layer's events instead of dropping them. The checkpoint scans, writes a closing sentinel, and reconciles the kept events up to it. The Layer is covered once both sentinels were routed in the same generation; a restart or overflow in between means the scan is retried. The sender itself never scans. A new generation or an overflow ends coverage.
- **Routing:** the sender appends each routed path to the Layer's pending file. A covered checkpoint writes a sentinel and waits up to 200 ms for the sender to route it, then reconciles the pending paths. Otherwise it returns `pending_capture` and finishes with a scan, as on macOS.
- **Memory-mapped writes** (on both systems): file events don't see writes through shared memory maps, and a second write to an already-dirty page doesn't change the file's timestamps. The sender lists files in Layers that a process has mapped for writing and adds them to the pending files, marked "hash". The pass interval starts at a few seconds and stretches so passes stay under a fixed share of one core. Each pass writes a per-Layer timestamp. A checkpoint runs one pass for its own Layer first if that stamp is older than the interval; Publish, Stack, Update and hibernation always run one for their own Layer; a writable mapping found by hibernation's pass aborts it. So the pass doesn't depend on the sender being alive. Checkpoints, and the Publish, Stack and Update scans, hash those files rather than trusting stats, and hash each once more after its mapping is gone. The remaining limit: a file changed only through a mapping that opened and closed between two passes, with no later timestamp change, can be published stale until it next changes. It can never be lost, because every discard checks bytes first (byte check, section 4). The gate measures how often it happens, on Linux and macOS.
- **Lifetime:** the sender keeps the watch while a Linux Layer has an open turn or a write in the last 15 minutes. (An open turn always means its session's process, ID plus start time, is alive; section 7, Hooks.) After that the sender exits, and each Layer gets its one scan on next use.
- Without setup (containers without root), Linux falls back to a stat scan at every checkpoint.
### Checkpoint capture
- **Boundary:** the reader flushes the FSEvents stream (FSEventStreamFlushSync) and processes every delivered path before treating capture as complete. Reaching an event ID alone is not proof.
- **Clean journal** (no gap, no dropped-event flag): the checkpoint reconciles only the paths the journal names.
- **Coverage uncertain:** the checkpoint returns `pending_capture`, not success.
  - **Bounded:** if the flush completed and the journal only flagged specific folders (must-scan-subfolders), the checkpoint completes after a targeted reconcile of those folders.
  - **Unbounded:** if the flush didn't complete within 200 ms, or there was a gap or dropped events, the affected area is unknown. The checkpoint completes, and reports durable, only after a capped full scan of the Layer.
- **Who finishes it:** the checkpoint's own process, after the hook has returned, and then it exits. It is detached from the hook's process group, so a harness that kills the group on hook exit doesn't stop it. If it is killed anyway, the next Javelin invocation in that Layer finishes the checkpoint.
- The agent's turn is never blocked. Status shows the checkpoint as pending until it completes.

### Full scans
- **What a scan is:** a stat scan against the Layer's index, reading metadata only.
  - It skips ignored folders that hold no base path, and always checks every base path, wherever it lives.
  - It hashes only files whose size, mtime, ctime or inode changed.
  - A file whose timestamps are within 2 s of the last index write is re-hashed even if they match. That catches same-size rewrites inside one timestamp tick and tools that restore old timestamps.
- **Publish, Stack and Update** each run one stat scan of their own Layer before acting (100k stats: under 300 ms warm; measured about 400 ms cold on Linux XFS). The journal only speeds up checkpoints and never decides what is published.
- **At checkpoints, a full scan runs only on:**
  - a journal gap or dropped events, or a journal flush that didn't complete within 200 ms;
  - a volume without a usable journal;
  - Linux without the watcher (no setup, or the Layer is not covered since the sender's last restart);
  - hibernation;
  - a recovering Layer.
- **Cap:** full scans at a time per machine follow the adaptive limits (section 4, starting at 2), queued, and reported in status. Recovering Layers count against the cap.
- **Correctness:** nothing a hook missed can be published, because Publish, Stack and Update scan first.

### What gets saved when
- Edit and write tools: per tool call.
- Shell-command writes: per tool call where the journal answers within the hook budget; otherwise at the next checkpoint (turn end). On Linux without the watcher, shell writes not seen by hooks are caught at the checkpoint scan.
- Writes from background processes, long builds or human editors: at the next checkpoint or scan.
- A single long shell command fires no hooks, so nothing is saved until it returns.

### Ignore rules and holds
- **Tracked paths are always captured.** Ignore rules, default or repo-written, never apply to a path that exists in the Layer's base version. Editing a tracked `build/gulpfile.ts`, `dist/` file or test certificate is always saved and published.
- **Ignored outright for new paths** (`.javelinignore` defaults):
  - .env* (except .env.example and .env.sample);
  - OS junk;
  - declared warm folders;
  - unambiguous dependency and cache folders: node_modules; target next to a Cargo.toml; .venv and venv with a pyvenv.cfg; `__pycache__`; .next, .nuxt, .svelte-kit, .turbo, .gradle, DerivedData, .zig-cache.
- **Held, not ignored, for new paths:** new dist/ and build/ folders, and new key or cert files (*.pem, *.key, *.p12 and similar), with `ambiguous_path_held`.
- A repo overrides any default explicitly in its config.
- `status` shows how many new paths the default rules ignored, and `javelin status --ignored` lists them.
- **How a hold works:** a held save gets no log position. Its bytes go to the Layer's local stash with a full flush. Later ordinary saves get positions and upload normally, so nothing stalls. `javelin release <path>` appends the save to the log at a new position; an ignore entry or removing the file also settles it.

### Secrets
- Before upload, a secret check (known token formats plus high-entropy assignments) holds matching saves with `secret_suspected`.
- A repo allowlist (paths and fingerprints) settles false positives, such as test fixtures and minified files, once for everyone.
- Session records are redacted at capture.
- **Purge:** `javelin purge <hash|path@version>` (owner only) deletes the bytes on the node and in caches, and keeps the hash as a tombstone that blocks re-upload. Versions stay intact, and history shows "purged".

### Bulk and size guards
- **Bulk-add guard:** a reconcile that would add more than 5,000 files or 200 MB under one folder that is new in this Layer holds them with `bulk_add_suspected`.
- **Size cap:** files over 100 MB (default) are held until saved with `--allow-large`.

## 8. Save, sync and durability

### States
| State | Meaning |
|---|---|
| saved | Survives a process crash: records written and checksummed |
| checkpointed | Survives power loss: capture complete and the Layer log fully flushed locally |
| uploaded | Held durably by the node; the sender updates it when the node acknowledges |

Status shows all three, plus unsaved work and holds.

### Save
- Clone or snapshot the file, hash it, append the bytes and record to the Layer's log, then update the index.
- Saves between checkpoints never flush. They survive a process crash, and the sender uploads them within seconds when online.

### Local flush per checkpoint
- Every checkpoint does a full flush of its own Layer log, online or offline: F_FULLFSYNC on macOS, fsync on Linux. It completes on that flush (once capture is complete); it never waits for the node.
- Checkpoints come at turn ends, about once a minute per agent, so 100 agents cost about 2 flushes per second.
- Flushes are per Layer log, never grouped across Layers.

### The sender
- One sender process per machine. It starts for the reasons listed in section 3, coalesces saves into one batch per Layer per 2 s window, and exits after 30 s idle.
- It holds no state of its own: the local logs are the queue, so killing it loses nothing.
- It never reconciles or scans. Scans belong to checkpoints and commands; the Linux watcher only routes paths.
- A checkpoint asks the sender to send the Layer's log through the checkpoint position at once, outside the 2 s window.
- It also registers new Layers, keeps the spare clones, empties the trash queue (section 4), runs the Linux watcher (section 7), times the load probe, and drains queues (section 10). It stays alive while a clone, scan or build is running, while a trash folder has items, while the send queue has items and the node is reachable or no retry job is installed, or, with the watcher running, while a Linux Layer has an open turn or a write in the last 15 minutes. When unsent network work is its only remaining reason to run and the node is unreachable, with the OS retry job installed, it exits after 30 s. - **Pending items:** the queue folder holds one item per Layer with unsent log records, plus one item per queued Publish. A Layer's item is created under its save lock before the first unsent record is appended, and removed under the same lock only after the node has acknowledged the log through its tail. Checkpoints don't flush items, so they keep their flush budget; a queued Publish flushes its item before acknowledging. The OS job also runs once at login and recreates items for any Layer whose log is ahead of its acknowledged position, which covers an item lost in a crash. Sync removes items whose Layer is gone or fully sent. The sender holds its own sender lock for its whole life, which only marks it as alive.

### Batching and storage writes
- Small files ride inside the batch object. Only chunks of large files (over about 4 MB) are stored per hash, straight to the node's object storage, and chunks the node already has are skipped.
- Neither bytes nor logs pass through the ordering point, which only ever sees Publish.
- The number of storage writes follows active Layers, not saves or files, which keeps the owner's bill proportional to activity.

### One upload per Layer
- Within one process, a Layer has at most one upload in flight. A checkpoint never opens a second one.
- Each batch carries an ID, and a retry returns the first result.
- Each batch carries the expected log position. A batch whose records the node already holds, from the same device at the same positions with the same hashes, is treated as already applied. If the node holds a matching prefix from the same device, it appends the rest. Only a mismatch is `layer_diverged`. So the sender and sync overlapping is safe.

### Local log reclaim
- The local log keeps only:
  - the bytes of the Layer's current state, so the Layer can be rebuilt offline;
  - every queued or frozen Publish snapshot;
  - every save the node hasn't acknowledged;
  - every pinned base.
- **Reclaimable:** superseded payloads, meaning older contents of a path that the node has acknowledged and that nothing above depends on. Compaction drops only their bytes, never the records or hashes, so an offline-suffix resend can name a dropped payload by hash, which the node already holds. The node keeps full history.
- Local disk per Layer therefore follows its current changes, not its edit count.

### Rebuilding from what survives
- A deleted or corrupt Layer folder is rebuilt from base + log.
- A deleted local store is refetched from the node.
- A bad base copy is detected by hash and rebuilt.
- Multi-step actions write their intent first and are finished or rolled back on the next command.

## 9. Publish
Publish makes the whole Layer the next version atomically, or reports a conflict. Javelin never invents a semantic resolution.

### Before sending
- The Layer is scanned (section 7), checkpointed and uploaded. Bytes and log are already on the node, so the request itself is small.
- **The request:** the action ID, the observed base B (the version the Layer was on when the snapshot was taken), and the change list (path, content hash or delete, mode). What gets published is exactly that list. The node checks it against the uploaded content by hash.
- **Holds:** an immediate Publish refuses while the Layer has held paths (`secret_suspected`, `ambiguous_path_held`, `bulk_add_suspected`, or an oversized file), and names them, because the folder holds work the log doesn't. A queued Publish's snapshot is not blocked by holds created after it.
- **Open sibling turns:** `sibling_turn_open` warns; `--force-open` overrides.

### The change list
- **Reference state, per path:** whichever is newer: the observed base B, or the Layer's own last published version of that path, and the latter only if it is newer than B.
- The change list is every path whose current state differs from its reference state, each sent with its current state (content hash, mode or delete).
  - A file the Layer added in an earlier Publish and later deleted is sent as a delete.
  - A file it edited, published, then restored to B's content is sent with the restored content.
  - After the Layer updates past its own Publish (its base is now V2, newer than its V1), a deliberate re-edit back to an earlier value is a change against V2 and is published.
- The same reference state is used for change detection, the conflict check and `layer update`'s merge base.

### Path index and conflict checks (on the node)
- **Path index:** path to the last version that changed it, with a case-folded, Unicode-normalized key and a live/deleted flag. It is updated inside the serial step, so it always matches the latest version.
- The node looks up each changed path, and its ancestors and descendants, in the index. A Layer 10,000 versions behind costs the same as one that is current.
- **Conflict:** a path changed by any version after its reference state, and by this Layer.
  - Parent/child counts: one side deleted or replaced a folder while the other changed something inside it, or a file and a folder share a path.
  - A Layer that removed every path the base had under a folder counts as deleting that folder, so moving or renaming a folder conflicts with a new file added inside it.
  - **Own-version exemption:** versions published from this same Layer, confirmed by their action IDs, never count. A Layer never conflicts with its own earlier Publish.
- **Collision check:** the new version may not hold two paths that are equal ignoring letter case or Unicode normalization (Foo.ts vs foo.ts), since that breaks macOS and Windows checkouts.
- **Result:** no conflict gives a new version applied on top of the latest. A conflict returns the full list as data, and nothing changes.
- The action ID is stored in the version record, so a retry at any later time returns the same version.
- **The serial step** is only the path-index check and update plus one append. The root tree, history, blame and search indexes and other derived data are computed after ordering, from the change list, in order.

### Same-file edits
- Publish refuses. The node never merges contents, so every file in every version existed on a real disk.
- `javelin layer update` merges non-overlapping line edits inside the Layer, where the agent can see and test them.
- `publish --update`: on refusal it updates, merges and republishes when clean, up to 5 attempts with random delay. After that it returns the conflict as data. Every response lists what was merged in.
- Real overlaps reach the agent as data. Files are left as the agent wrote them, with no conflict markers.
- A stale base alone is not a conflict. Refreshing is the Layer owner's choice.

### One outstanding Publish per Layer
- A Layer has at most one Publish that is sent and unresolved.
- **Unsent** (queued offline): asking to publish again moves the same request to the newest checkpoint, with a new snapshot written and flushed. It stays one request.
- **Sent:** a publish request made while another is sent and unresolved records no snapshot. It returns `publish_in_flight` with the outstanding request's status. The agent asks again after it resolves, and the snapshot is taken then. The Layer keeps saving meanwhile.
- **Conflict:** the Layer shows it, and nothing else from that Layer is published until the agent or owner acts.

### The frozen request
- Before its first network send, a Publish request is written and flushed to disk in its frozen form: action ID, observed base, change list, and a "sent" mark. Only then does it go out.
- A frozen request is never edited or moved. After a restart, Javelin resolves it by asking the node for that action ID, or replays exactly that request.

### Throughput gate
- 50 publishes/s per repo at p95 under 250 ms; the stretch target is 500/s. For scale, Scion peaks at about 0.35 merges/s.
- The node round decides how the node meets this.

## 10. Offline and recovery
Online is assumed for speed, never for correctness. A node that is offline behaves the same as a machine that is offline.

### What works offline
- **Works:** create (from cached and pinned versions), save, checkpoint, Stack, update to cached versions, reopen and widen within pinned content, local search, and Publish (queued).
- **Restore** works for content still held locally: the current state, pinned bases, queued snapshots and unreclaimed payloads. Older content returns `offline` and names the node. There is no extra retention window.
- **Unavailable, as status says:** the collision radar, node search, archive packs, the remote build cache, widening outside pinned content, and hibernation of Layers whose saves the node doesn't yet hold. So offline at the machine budget, creating a Layer returns `budget_exceeded` and names the Layers to close.

### Queued Publish
- Publishing offline is accepted as queued. Queuing writes the snapshot (observed base, full change list, action ID) to disk and flushes it before returning success. The bytes are pinned.
- Status shows "publish queued, offline".
- **Draining:** any Javelin invocation on the machine, in any Layer or repo, wakes the sender if queues have items and never waits for queue draining. The sender (or `javelin sync`) drains every queue: logs first, then queued Publishes, each with its own observed base. Only `javelin sync` and the foreground Publish attempt wait for draining; commands that need node data to answer (show, ls, search outside a sparse scope) still fetch it.
- **Status everywhere:** `javelin status` anywhere on the machine lists queued and failed Publishes across all Layers. A Publish that comes back with a conflict is shown there and in the next response in that Layer. The Layer stays unpublished and unchanged.

### The OS retry job
- `javelin hooks install` installs one OS job, for good. Nothing is registered or removed per queue, so the OS shows no repeated background-item notices.
  - **macOS:** a launchd agent with QueueDirectories and ThrottleInterval 60. The OS runs `javelin sync` only while the queue folder is non-empty.
  - **Linux:** a systemd user path unit that starts `javelin sync` only while the queue folder is non-empty, so nothing wakes when nothing is queued. `javelin sync` exits 0 only on an empty queue. The service has Restart=on-failure, RestartSec=60 and no start limit, and the path unit sets TriggerLimitIntervalSec=0 (systemd 250 and later), so a crash or kill can't make systemd disable the job. Setup enables lingering, so the job runs on headless machines after logout. Without lingering, status says the queue waits for the next login. Without systemd (most containers), the sender stays alive while the queue has items.
- `javelin sync` retries with backoff inside one run, at most 60 s apart, sleeping in between, and exits when the queue is empty. The OS-job sync uses the sender's lock only as a wake signal: while a sender is alive it waits on the lock (no CPU), and releases it the moment it gets it, then drains. A sender that starts while sync is draining never waits for it; both may send, which is safe (One upload per Layer, below), and sync goes back to waiting after its current try. While alive, the sender retries with the same backoff, at most 60 s apart. An interactive `javelin sync` records each Layer's log position and each queued Publish's action ID when it starts and waits only for those; offline it returns `offline` with the remaining count after one failed try. A foreground Publish waits only for its own Layer's log through its checkpoint and its own result, for a bounded time; it then returns `queued` if never sent, or "sent, unresolved" (`publish_in_flight`). A queued Publish is frozen or replaced only under the save lock, so every drainer sends the same frozen request. The OS-job sync exits 0 only when the queue folder is empty, so the path unit can't spin. That catches the network returning.
- The queue folder holds only sendable items. Conflicted or held Publishes, and items that can't be sent (expired sign-in), move to a sibling folder and show in status, so they never trigger the job. Signing in again moves unsendable items back.
- It catches both cases: the network returning, and the node returning on a healthy network. Status shows it.

### Unclean-start recovery
- **Unclean start:** the machine's boot ID changed while a Layer was open, or the Layer's "clean close" mark is missing.
- Recovery runs before capture resumes in that Layer. It is restartable, with progress kept in an intent record.
- **Node reachable:** first append any tail of this device's log that the node holds beyond the local log.
- **Then check every path in the Layer:**
  - Logged paths are compared by content against the log's latest state for that path. Deletions and modes count. This costs the size of the Layer's changes.
  - Paths with no log record are checked by stat against the clone's recorded stat, and by content against the base only on a mismatch.
- **Cases:**

| Disk copy | Action |
|---|---|
| Equals the latest logged content (or the base, for unlogged paths) | Nothing |
| Equals an earlier logged content | Restore the latest; keep the disk copy in the stash; report the path (it can undo a legitimate un-checkpointed revert) |
| Matches nothing, modified after the restart | Kept as a new save |
| Matches nothing, modified before the restart (including a torn, never-logged file) | Disk copy to the stash; restore the logged or base content; report the path |

- A stale or torn disk file is never saved as a new edit. Recovery lists every path it restored.

### Offline-suffix resend
- **Node unreachable at restart:** run the same checks against the local log alone, which holds every checkpoint. Mark the Layer "recovering" and let work continue.
- **On reconnect:**
  1. The Mac and the node find the last checkpoint whose content hash both hold.
  2. The Mac sends its entire surviving local suffix after that point, in order, including checkpoints flushed before the crash and records written after the restart.
  3. The node accepts this from the same device as a rebase, never `layer_diverged`.
- The node round decides how to make that exchange atomic.

### Local log wins
- After a restart with the node unreachable, the local log is the truth.
- The node's un-checkpointed tail beyond the shared checkpoint (saves uploaded but lost locally) is never spliced into the Layer. It goes to the stash and is reported as data ("recovered from node: 3 paths, see javelin stash"), so an acknowledged newer copy is never dropped silently.

## 11. Agent interface

### Output contract
- JSON on every command, with stable error codes. Every error names the next command.
- No prompts, editors or pagers. The current folder is the Layer.
- Short output: counts before lists, paging, byte limits.
- Retries are safe (every action carries an ID), and conflicts come back as data.

### Error codes and states
| Code | When |
|---|---|
| `offline` | A command needs the node, such as restoring content not held locally |
| `layer_diverged` | A second device appends to a Layer |
| `budget_exceeded` | An admitted operation (create, private install, store build, reopen or widen) can't fit and nothing can be freed; names the Layers to close |
| `deps_shared` | `rebuild` asked on a shared dependency tree; names `javelin deps private` |
| `deps_missing` | `rebuild` asked with node_modules absent; names the install command |
| `secret_suspected` | A save matched the secret check and is held |
| `ambiguous_path_held` | A new dist/, build/, key or cert path is held |
| `bulk_add_suspected` | A huge new folder is held |
| `sibling_turn_open` | Publish while another session in the Layer has an open turn |
| `publish_in_flight` | Publish while another Publish from the Layer is sent and unresolved |
| `pending_capture` | A checkpoint whose capture is still finishing |
| `update_incomplete` | Update or Stack skipped a path that a process has mapped for writing; retried on the next command |
| `disk_full` | The Javelin volume is at its reserve; saves and admissions refuse |

### Status
`status` answers in under 50 ms. It reads cached news and never waits on the network. It shows:
- the Layer, its base, and whether it is full, sparse ("sparse: N paths not on disk"), lazy, hibernated or recovering;
- unsaved, saved, checkpointed and uploaded work, "dirty since T", and pending checkpoints;
- holds, with their paths;
- how far behind the Layer is, with the age of that news;
- conflicts, and queued and failed Publishes across all Layers on the machine, plus the retry job;
- queued full scans, and on Linux the watcher's coverage;
- the trash queue (items and entries still charged) and recovery copies;
- private dependency trees and their entry counts;
- how many new paths the default ignore rules skipped;
- machine pressure: materialized entries against the budget, free disk, memory pressure and the count of live Layers.

### News and the collision radar
- The node sees every Layer's changed paths live, and every Javelin response carries news: "Layer fix-auth also changed src/auth.ts 40 s ago"; "42 versions behind, 2 touch your files".
- Javelin never changes a Layer on its own.

### Hooks install
`javelin hooks install` sets up hooks for Claude Code, Codex, Cursor, Gemini CLI and others. The hooks capture session records and saves, add context (sparse notes, frozen-store errors, materializing), and reopen hibernated Layers. It also installs the OS retry job. `javelin setup` (once, with sudo, Linux) creates the cloning volume and the watcher helper.

### Doctor
`javelin doctor` checks:
- the hooks installed per agent tool;
- journal availability, and on Linux the watcher's coverage;
- volume clone support and the filesystem tier, and on Linux the volume mount, direct I/O, the watcher helper and lingering;
- indexing exclusions;
- the budget;
- store integrity: the local store, the dependency store and frozen trees against their hashes;
- native modules that fail to load.

### Commands at a glance
| Command | Purpose |
|---|---|
| `layer create` (`--full`, `--lazy`), `layer open`, `layer update` | Create, reopen, update a Layer |
| `widen`, narrow | Change a sparse Layer's scope |
| `publish` (`--update`, `--force-open`) | Publish the Layer |
| `release <path>` | Release a held path |
| `status` (`--ignored`) | Layer and machine state |
| `ls`, `show`, `search` | Read the whole repo, from the node for paths not on disk |
| `env` | Per-Layer environment (section 6) |
| `deps thaw`, `deps share`, `deps private`, `deps refresh` | Dependency trees |
| `changed`, `hash`, `version --json` | Build-tool inputs |
| `sync` | Drain queues |
| `purge` | Owner-only deletion of content |
| `watch` | Optional foreground watcher |
| `hooks install`, `doctor` | Setup and checks |

### Operations
| Operation | Cost | Correctness |
|---|---|---|
| Create Layer | Clone base + update the changed paths | Intent record; a half-made Layer is finished or removed on the next command |
| Save | Changed files | Per-Layer lock; bytes before pointer; checksummed records |
| Update to a newer version | Paths changed in between | Scan, then a checkpoint; each file replaced by atomic swap (renamex_np RENAME_SWAP / renameat2 RENAME_EXCHANGE); the displaced file goes to the trash with its expected hash, so a late write, even through an open handle, is saved from it (byte check, section 4); a path with a live writable mapping is skipped: it is recorded in the Layer record with its old reference state and intended incoming state, both pinned until it settles; Publish refuses with `update_incomplete` (naming the path and the process holding the mapping) while any remain, and the next command retries against the current file |
| Stack (one Layer's changes into another) | Source Layer's changes | Same rules as Update |
| Publish | Changed paths × index lookups | Section 9 |
| Revert, restore | Paths that differ | Always a new version or save |
| Diff, history, blame, search | Size of the answer | Node indexes built after each Publish |
| Attach on a new machine | Only the part opened | Every piece verified against its hash |
| Hibernate / reopen | Rename aside and stub, then trash / rebuild from base + log | Only idle Layers whose saves are flushed and on the node; deletes only what the log or base holds, or what is reproducible (section 4 rule) |

## 12. Settled decisions

### Settled by the owner
- The repo is the World: an ordered, immutable line of versions with one ordering point, the repo's node.
- Work happens in Layers, isolated folders that look like ordinary directories to every tool. No virtual filesystem, always-on process or kernel extension on the developer's machine. A real cloning volume that Javelin creates once on Linux is allowed.
- Saving is automatic. There is no commit and no push.
- Publish makes the whole Layer the next version atomically, or reports a conflict. Javelin never invents a semantic resolution.
- Stack brings one Layer's changes into another.
- A parent agent owns a Layer, and its subagents share it unless the parent asks for a child Layer.
- Session records are captured with the work.
- Javelin never runs, schedules or orchestrates agents.
- Online is assumed for speed, never for correctness.
- Conflicts are structural. A stale base alone is not a conflict.
- Rejected: per-tool-call rewind, stale-read detection, and a custom DB unless measurements force one. No Git primitives.

### Settled in review
- **Shared installed trees are the default** for npm, pnpm, yarn (node-modules linker) and bun, not archives-only. The shared tree is the main entry saving (about 300k to 2k entries per Layer), and the input contract (full key, isolated build folder, stripped environment) is complete because every tree, pnpm's included, is wrapper-built.
- **Native installs keep shared trees.** Installed trees never leave the machine, and every Layer on one machine sees the same host libraries. The real risk is staleness after a host change (for example a Homebrew upgrade of libvips), covered by the OS version and toolchain fingerprint in the key, the host-library record, `deps refresh` and doctor. Repos that want stricter rules set `deps.share = "archives"`.
- **The no-daemon rule, worded exactly** (the owner asked for Fable's ruling): nothing runs when no one is working, no process holds state that isn't on disk (except rebuildable speed-ups whose loss costs one scan), and any process can be killed with no loss. The sender (with its Linux helper child) is the one on-demand worker; there is no always-on process, since that would be one point of failure for 100 agents and would still need all the file-based recovery.
- **Entry savings are claimed only where they exist.** Without a virtual filesystem, a full Layer has one folder entry per path, the same as a full checkout. Clones save bytes, not entries. The source-entry ratio for full Layers against a matched full checkout is about 1:1; the dependency-entry ratio (about 300k to 2k per Layer) applies to all Layers.

### The four answered questions
1. **Same-file edits:** Publish refuses, and `publish --update` merges in the Layer and republishes, capped at 5 attempts, with a report of what was merged.
2. **Untested combined versions:** accepted. The check-status field is reserved now; later the default base can be "latest passing".
3. **Sparse Layers:** yes. Full by default up to 100k entries when no scope is declared; a declared or proven scope at any size; paired with hibernation.
4. **Deleting content:** purge the bytes, keep the hash as a tombstone that blocks re-upload. Session records are kept by default, redacted at capture and purgeable the same way.

## 13. Proof gate (must pass before GA)

### Setup
- A 32 GB M-series Mac (APFS), and a Linux box on ext4 with the volume `javelin setup` creates.
- Repos: a 100k-file repo, a real TypeScript/JS monorepo (pnpm or bun workspaces, several packages) and a real Rust workspace.
- 100 scripted agents replay recorded real agent sessions (tool calls, edits, builds), so 100 model clients don't dominate the measurement.
- Three counts are reported separately: 100 Layers actively building, 100 Layers live but idle, and 1,000 registered (mostly hibernated).

### Whole machine, head-to-head
- Three runs of the same task set:
  1. plain git worktrees;
  2. git worktrees with the same shared package store and remote cache, as an honest baseline;
  3. Javelin Layers.
- **Measured:** whole-machine peak memory and swap; total CPU-seconds; disk bytes and folder entries; responsiveness (p99 of a fixed probe command and of input latency); time from task start to first green build; Javelin's own CPU and memory.
- **Against run 2:** at least 5x less disk (the Rust target excluded, its disk target set from measurement); at least 3x fewer entries for scoped work only; at least 2x fewer CPU-seconds; no swap storm; probe p99 under 50 ms and no worse than run 2's.
- **Against run 1:** at least 10x less disk and 5x fewer CPU-seconds.
- Full Layers are gated on absolute footprint, disk bytes and responsiveness. The source-entry ratio for full Layers is stated as about 1:1; the dependency-entry ratio is reported for all Layers.

### Javelin's own numbers
- CPU under 5% of one core on average; total memory under 200 MB; idle RAM per Layer under 10 MB (it starts no per-Layer processes).
- Create returns in under 50 ms. Ready p95: under 100 ms for a 10k-entry sparse scope from a warm base, under 1.5 s for a full 100k-file Layer on APFS; the Linux target is set from measurement.
- Hook p95 under 30 ms (edit tool and shell). Status p95 under 50 ms.
- Stat scan of 100k files p95 under 300 ms warm; the cold number is reported (about 400 ms measured on Linux XFS).
- Save-to-node p95 under 3 s.

### Layers and the machine
- 100 active full Layers of the 100k-file repo, and separately the JS monorepo at the entry budget with installs done (stating the count reached). 1,000 total Layers, the rest hibernated. Materialized entries stay within the budget at every admission and promotion (a running build may overrun temporarily, normally inside the build headroom, and is settled at promotion) and the machine never freezes.
- 100 creates at once: time until all are ready, and the probe p99 meanwhile.
- Hibernate (lock, rename aside, scan, stub) p95 under 2 s for a full 100k-file Layer. The trash drain is measured separately, including dependency folders and the byte check (about 100k uncached reads per full Layer), since admissions under pressure wait on it. Reopen of a full 100k-file Layer p95 under 2 s on APFS (Linux from measurement), with ignored and local files restored.
- Whether APFS clones share cached file pages (Linux reflinks don't). Plain rg in a Layer reads its clone; that cost is measured and reported.
- rg in a Layer never walks ignored folders.
- 20 agents each adding a different package at once: wall time until all are linked, against one agent alone.
- Hibernating 10 full Layers at once: probe p99 during the drain, against deleting them in place.
- A sparse-only run without setup reports its tier and meets the sparse numbers, with zero writes into shared stores.

### Capture
- Checkpoint cost with 100 Layers live and writing, cold cache included: total CPU and disk reads per round of turn endings. Full-scan cost is reported separately.
- Write, then checkpoint at once, 10,000 times: misses at checkpoint (expected near zero) and at Publish (must be zero).
- Linux watcher: checkpoint cost against the scan; write-then-checkpoint 10,000 times with zero misses for ordinary writes; memory-mapped writes: zero lost at hibernation, the stale-Publish rate reported on Linux and macOS, plus the pass cost and the interval it settles at; coverage after a sender kill and after an overflow.
- Fill the host disk with a concurrent writer, and separately fill the Linux volume: no XFS shutdown, and clean `disk_full` refusals for Javelin's own writes.
- Watcher load: sender CPU, kernel queue memory, overflow rate and sentinel-timeout rate with 100 Layers building.
- The FSEvents dropped-event rate under 100 building Layers, with rescans limited to flagged folders. Journal replay cost.
- The Linux scan cost per round of turn endings, without the watcher.

### Publish
- Clean Publish p95 under 250 ms at 50 publishes/s per repo (stretch: 500/s).

### Dependencies
- New Layer to first green build: within 2x of a warm rebuild in the donor Layer for the JS monorepo. Registry crates are never rebuilt for the Rust workspace. Zero writes into shared stores or other Layers.
- 100 agents run `npm ci` at once in Layers with the same key: one install, the rest relink; total entries added stay within 2k per Layer.
- 20 agents each add a different package: each new key adds one full tree of entries (evicted once unlinked). Bytes stay near the sum of the added packages where the package manager clones from its cache (pnpm, bun on APFS), and npm and yarn add a full tree's bytes. CPU stays near 20 clean links from local archives, and the report states both. Store builds run in build slots, so this line reports wall time as well as CPU and entries.
- Kill an install at a random point in 1 of 100 Layers: no Layer ever links an incomplete tree.
- The hoisted symlink layout works for npm, yarn and bun repos. The same holds for pnpm's isolated layout, including `.bin` and the per-workspace node_modules links.
- A patch-package repo: the patched code runs in every Layer and the store stays untouched.
- Private packages and thaw, both cases: a thawed transitive dependency actually runs the patched code. This includes pnpm's isolated layout, where a one-package clone must still find its dependencies; if it can't, the private-tree fallback applies.
- Turbopack with turbopackAdditionalRoots: the layout that works and the Layer count reached, for npm, pnpm, yarn and bun repos.
- One repo with a private registry and Puppeteer.
- New dependency keys per 100-agent run (key churn), and private trees per 100-agent run (so a common harmless flag that should take the fast path shows up).

### Build cache and build tools
- Single-flight: each target is compiled once across 100 Layers; a 90 s target with 100 waiting Layers compiles once. Targets longer than the claim deadline compile a few times, stated.
- Duplicate builds are reported per cache adapter (Turborepo, Nx, Bazel, sccache, Gradle), since the node's hold can't bound duplicates once a client has timed out.
- The Rust CPU win; whether Cargo reuses a cloned target at a different path; the disk saved by CARGO_INCREMENTAL=0.
- Turborepo and Nx hashing cost without Git.
- Each Git-dependent feature replacement (section 6) works.

### Crash and recovery
- Crash injection during save, upload, update, hibernate, reopen and Publish, plus killing the sender at random and cutting power while online:
  - kill -9: zero lost saves and zero corruption;
  - power loss: zero lost checkpointed saves and zero corruption;
  - hibernation never loses a file under either, including files inside node_modules (a private tree that differs from its clean baseline is kept, never deleted).
- Unclean-start recovery with the node reachable and with it unreachable at restart, checking the folder contents, not only the log.
- Power cut with several Layers checkpointing together, including one on an external disk: every acknowledged checkpoint survives.
- Recovery time and disk reads after a power cut with 100 live Layers.

## 14. Cut list
- pnpm's global virtual store mode: every package manager uses the wrapper-built, frozen tree per key instead.
- Node-side content merge, rename guessing, partial Publish, history rewriting, plugins and nested repos.
- Any virtual filesystem, FUSE mount or kernel extension, including File Provider.
- An always-on background process or hidden background builder.
- A local-first main path.
- Node search as the hot path.
- Cloning node_modules per Layer when a shared mode exists.
- Hard links into writable stores.
- A shared read-only link mode for warm build folders.
- Symlinking unchanged source folders to the base (breaks real-path imports).
- Hooks that replace or adopt a Layer's real node_modules.
- A shared jobserver for compiler processes (see open measurements for the one condition that brings it back).
- Grouped flushes across Layers (see open measurements).
- Separate background deleters (the trash queue replaces them).
- Fixed concurrency caps (adaptive limits replace them).

## 15. Deferred to other rounds, and open measurements

### Node and storage round
- How the node meets 50 publishes/s per repo (stretch 500/s).
- The details of `layer_diverged` and one-writer enforcement.
- Making the offline-suffix exchange after recovery atomic.
- The on-disk format of the local log.
- Node storage layout on the owner's Cloudflare account.

### CI round
- The trusted builder that writes the shared build-cache namespace.
- Check results keyed by tree, the check-status field, and a "latest passing" default base.

### Forge round
- The javelin.codes forge.

### Measured on Linux (4 vCPU / 8 GB cloud VM, kernel 6.18, XFS reflink on a direct-I/O loop device over ext4)
- fanotify filesystem mark, bounded default queue: 533k events from two full-tree copies plus 10,000 write-then-sentinel pairs, with zero overflow and zero missed writes. Reader CPU was 1.1 s and memory 2.4 MB.
- Folder handles: 12 bytes each; 10,526 folders recorded in 119 ms.
- Stat scan of 110k entries: about 105 ms warm, 382 ms cold on XFS (805 ms cold on ext4); 8 warm scans in parallel finish in 0.78 s.
- Reflink clone of 110k entries with cp: 2.2 s each, 4 in parallel in 4.9 s, about 75 MB of metadata per clone (an estimate from total use after 12 clones, to be confirmed by a before-and-after measurement); a full ext4 copy takes 5.3 s.
- Probe p99: 0.84 ms idle, 15 ms during one clone, 41 ms during 4 parallel clones, 29 ms during 8 parallel tree deletes, 41 ms during the same deletes queued at idle I/O class.
- Writable-mapping pass over 664 processes: about 7 ms.

### Open measurements
- The per-machine entry budget (about 10-20M on a 32 GB Mac).
- FSEvents per-file history and replay cost on real machines.
- Whether APFS clones share cached pages. If not, large read-mostly trees (dependencies) are already shared by link, and `javelin search` covers search over the base.
- The top-level symlink layout into frozen trees (hoisted and pnpm isolated), and the Turbopack options.
- Dependency key churn. If manifest edits (scripts, version) cause churn, the key hashes only install-relevant manifest fields: dependencies, devDependencies, optionalDependencies, peerDependencies, overrides/resolutions, workspaces, packageManager and install scripts.
- The Rust CPU and disk numbers, and whether Cargo reuses a cloned target at a different path.
- Turborepo and Nx hashing cost without Git.
- The adaptive-limit targets (probe p99 target, growth per quiet minute) on real machines.
- The loop-volume overhead against a native XFS partition, and the default image size.
- Linux full-Layer clone time with Javelin's own clone calls, which sets the Linux ready target.
- Flush stalls at checkpoints. Only if the gate shows them do grouped flushes return, and then grouped per device and acknowledged only after a flush that started after that log's sync completed successfully.
- Client-side Publish latency. Only if it matters, the snapshot and the checkpoint may share one flush.
- CPU oversubscription across Layers. A shared jobserver returns only if the gate shows oversubscription that single-flight and the shared caches don't fix.

## Merge notes
Places where the source rules conflicted or left a gap, and the reading this document uses:

1. **Hibernating offline Layers.** One rule allowed hibernation after a full local flush alone, so offline Layers could hibernate. The later online-first rule hibernates only an idle Layer the node fully holds. Kept the later: a Layer with saves not yet on the node does not hibernate.
2. **Moving an unsent queued Publish.** An earlier rule kept the request's original base when it moved to a newer checkpoint. The later rule says every request carries the base its snapshot observed. Kept the observed base.
3. **Store-build environment.** An earlier rule used a fixed set of variables with a store-owned HOME. The later rule keeps the real HOME, passes package-manager auth through and strips only Layer-specific variables. Kept the later. PATH to the toolchain and CI=1 stay, since nothing withdrew them.
4. **Lifecycle scripts.** An earlier rule ran any script that writes inside node_modules at store time by default. The later rule runs only named patch tools at store time and every other repo script per Layer. Kept the later; the repo config can still mark a script store-time.
5. **Single-flight hold length.** A 25 s hold cap (below Turborepo's 30 s client timeout) predates the rule that raises client timeouts. Read together as: a hold never outlasts the waiting client's timeout, and where a timeout can't be raised, waiters are released one at a time.
6. **pnpm wrapper.** One rule said pnpm needs no wrapper; a later rule wraps the whole pnpm binary. Kept the later. pnpm also follows the wrapper-built store path; its global virtual store mode is not used.
7. **Order under pressure.** Spare clones are "dropped first", and unlinked dependency trees go "before any Layer hibernates and before warm build folders". The source states spare clones are dropped first under pressure, before any Layer hibernates; this document keeps that and puts unlinked trees second.
8. **Freeze trigger.** Freezing "at the first Javelin invocation after an install changes the store" predates the build, check, freeze, publish order and the pnpm wrapper. It is replaced: every tree, pnpm's included, freezes before its key is published.
9. **Offline reconnect point.** An earlier rule gave post-restart records new positions after the node's last acknowledged checkpoint. The later rule starts from the last checkpoint whose content hash both sides hold and resends the whole local suffix. Kept the later.
10. **Checkpoint capture timeout.** The 200 ms limit was set for reaching the checkpoint's start event ID. The later boundary rule replaced that with an FSEvents stream flush and a "flush timeout" without restating the value. This document applies the 200 ms limit to the flush.
11. **add, remove, update, dedupe, rebuild.** One rule has the real package manager edit the Layer's manifest and lockfile, then build the new key; a later rule runs it away from the fast path. Combined: add, remove, update and dedupe run in a fresh build folder, their manifest and lockfile edits land in the Layer, and the Layer is linked to an existing complete tree for the resulting key or to the newly published one. rebuild runs only on a private tree.
