# Javelin node architecture (javelin-node)

Draft 6, 2026-12-11. This is the end state: thousands of developers, with agents doing most of the work, storing every repo on nodes they run themselves.

## 1. Goals and boundaries

### Goals
1. **The node is the repo.** Every version, Layer log, byte, review, thread and index lives on the owner's node, in the owner's account.
2. **Agent scale on one repo.** 100 agents on one machine, and many machines, saving continuously; 50 publishes/s per repo at p95 under 250 ms measured in the node's region, stretch 500/s.
3. **Cost follows machines, Publishes and stored content,** never agents per machine, saves or files per save. Idle repos cost only their stored bytes.
4. **History never rewinds.** A Publish's result, success or stable rejection, is final only once it is in R2, and version numbers are never reused.
5. **Verifiable.** Every object is named by its hash and checked before anything points to it.
6. **Plain about money.** The design states what a free account carries and what bigger workloads cost on the owner's bill.

### Boundaries (locked)
- One node per owner account, holding many repos. Each repo has one ordering point.
- The node is never user-facing. Javelin runs no node and holds no repo data.
- Primary home: the owner's Cloudflare account. Second home: the owner's own computer, running the same code (section 16).
- No Git anywhere.

## 2. The one rule: R2 is the record, objects are the index

- Facts the node must keep are written to R2 as immutable, create-only records (R2's conditional put refuses an existing key).
  - **Before the result is final:** version groups, which carry every Publish outcome (World); Control's records (roles, grants, revocations, purges, passkey pins, audit log); content (batches and chunks).
  - **Within 10 s, from a durable row:** Device acceptance journals and Collab records. These rows are durable in Cloudflare's replicated object storage the moment they commit; the window matters only for a rebuild after an object's storage is corrupted or lost (section 13).
- Durable Objects hold indexes, hot state and caches, each rebuildable from a **snapshot plus the records after it**. Every journal is compacted that way (section 13), so rebuilds and moves cost the size of the repo, not of its history.
- **One pending-work rule** for everything that must happen after a commit (sealing, journal flushes, Hub delivery, index runs): the producer writes a durable "pending through position N" row and sets its alarm in the same transaction, and clears it only when the consumer acknowledges N. Each object has one alarm, shared by every kind of pending work through a due table. The alarm handler re-arms itself with backoff as its first act, before doing any work, so a failing handler always leaves a future alarm and an idle repo never strands its last item.

## 3. The shape of a node

One stable script holds the Durable Object classes and the **entry handler**; one R2 bucket holds the records; the thin front Worker (forge section 5) only forwards to the entry handler over the service binding and holds no secret.

| Object | One per | Holds | Busy when |
|---|---|---|---|
| **Control** | node | members, roles, pinned passkeys, invites, the repo registry, the forge revocation file copy, the account gate, public-site leases, webhooks, the R2 budget | role changes, revocations |
| **Session** | device or delegate | that device's 30-day node session, its roles per repo, revocation state, its delegates, the Hub shards holding its sockets, its duplicate-request window | every request from that device (one small check) |
| **World** | repo | the path index, recent version and outcome rows, the seal cursor, gate facts, Layer generations, reservations, the incarnation number | Publish |
| **Device** | device, per repo | every Layer that device writes in that repo: log index, checkpoints, holds, the held-hash set, preparations, upload intents, its unpublished chunks | uploads |
| **Collab** | repo | the Layer registry, requests, reviews, threads, check runs, releases, proposal rows and pulls, the event log, the collision radar (in memory) | reviews, Layer creates and takes |
| **Indexer** | repo | the derived-data cursor, manifests, snapshots, run state | after sealing |
| **Hub** | node, split by user past its ceiling | open WebSockets, subscriptions, inbox cursors | events and waits |
| **Cache** | repo, sharded by key prefix | build-cache entries and single-flight claims | builds |

- **Why Device objects:** a device is already the single writer of its Layers, and its one sender sends every Layer in the same window. One request, one batch write and one row per machine per window carries all its agents' saves.
- **Why split at all:** an object runs one request at a time; uploads, reviews, indexing and events would queue behind Publish.
- **Location and jurisdiction** are node-wide, chosen at node creation: R2 sets them per bucket at creation, and the stable script creates every object in the same jurisdiction (for example EU). World gets a location hint near the bucket; hints are best effort. Jurisdiction covers storage and object execution, not the edge location where the entry handler first handles bytes; owners who need that too add Cloudflare's Regional Services to the node's domain. A repo that must live elsewhere goes on another node.
- **Per-object ceilings:** 10 GB per object; on the free plan the account's 5 GB total binds first (some Cloudflare pages list 1 GB per free object, so the fresh-account test settles it). World's path index for a 1M-file repo is about 200 MB; Collab moves closed threads and old events to R2 records and keeps only an index; Device objects drop closed Layers. Status shows each object's size against its ceiling.

## 4. Requests and authorization

- **The entry handler** verifies every request's device signature, then asks the device's **Session object**: is this device live, unrevoked, inside its duplicate-request window, and allowed this action on this repo? Only then does it act. Calls between objects carry a MAC from the stable script's own secret, and every object checks it, so a binding added by a scoped token gains nothing (the forge lock).
- **Every authority change is one recorded push.** Control writes the change to R2, then pushes it to every affected Session object in bounded steps, reductions (revocations, downgrades, removals) before additions, and returns when the reductions are done; a Control alarm resumes an interrupted push. That covers device and user revocation, role changes, roster changes from org owners, new entries in the forge revocation file (Control fetches it lazily under the forge rule and pushes what changed), and session ends.
- **Delegates** are devices with a parent. The parent's Session object lists its delegates and cascades every change to them in the same push: revocation, scope reduction, the parent's session ending. A delegate's own 24-hour expiry is checked locally. A delegate's Session and Device objects are deleted 30 days after it expires and its Layers close.
- **Who is fenced first:** a device or delegate revocation is one Session object (its delegates cascade from it), so it applies at once. A user revocation fences all of that user's Session objects in one parallel step before anything else, and `javelin revoke` returns only after they acknowledge. Larger changes (rosters, role changes across many users) run in the bounded steps above.
- **The cutoff:** every admitted request carries its admission time, and every object refuses to commit a mutation admitted more than 30 s earlier. The cutoff applies at each operation's **commit point**: a large Publish's final commit arrives as a fresh admitted request from the client, so it is checked again. Continuing a decision already committed (the remaining writer-change steps, folding staged rows, sealing) is exempt.
- `javelin revoke` reports the cutoff (the last affected Session's acknowledgement) and "all in-flight settled" 30 s later; the audit log lists everything the principal committed from the push's start through that drain deadline. Sockets close at the cutoff.
- **Gate facts live in World:** approvals, withdrawals, trusted-check facts and service-key revocations that gate a Publish are written to World first, then mirrored to Collab.
- **Build-cache clients** can't sign Javelin requests. The sender, running during builds, serves a loopback endpoint that signs and forwards each cache call. With no sender, the cache is off and builds run locally. Cache hits read R2 directly; only claims go through the Cache object. Free mode turns the build cache off by default, since one large build can use a day's requests.

## 5. Uploads

### What goes where (the locked VCS rule)
- **Files up to about 4 MB** ride inside **batch objects**: one per sender per window per repo, carrying every Layer's new log records. A window over 8 MB is split into several batches.
- **Files over about 4 MB** are split into chunks of about 1 MB, each stored per hash. Unpublished chunks are keyed under the device (`devices/<device>/chunks/<hash>`), so the device's own object owns their lifetime; the client first asks which hashes its Device object and the pack index already hold.
- **On every plan files stay in batches.** The client sends the SHA-256 of the whole batch, which R2 checks on the put. Where the plan's Worker CPU can't hash a large batch while streaming (the free plan's 10 ms), the Device object verifies each frame after the write by reading the batch back, inside its own 30 s CPU limit, before acceptance.

### Batch layout
- A header with the batch length and an index of every frame (Layer, position, length, hash), then the frames in the shared record framing (section 10), each length-prefixed. The entry handler hashes each inline frame as it streams to R2 with a known-length body.
- Key: `batches/<device>/<batch-id>`, random 128-bit ID, create-only.

### Acceptance
1. **Intent:** the Device object writes an upload intent row naming the batch key and every chunk or held hash the batch references. Intents pin what they name against GC.
2. **Write:** the entry handler streams the batch to R2 with the whole-batch SHA-256 check, verifying the signed body digest and, on paid plans, every inline frame's hash as it streams. Chunks are checked by R2. On free, the Device object reads the batch back and verifies the frames.
3. **Look up:** content the records name but don't carry must be a chunk the Device object holds, a hash in its held-hash set, or a hash in the pack index (looked up now, before the commit).
4. **Commit:** one transaction rechecks every Layer's position and generation, then writes one row for the batch (holding each Layer's new position and the batch's new hashes) and clears the intent.
- The node never acknowledges a save whose bytes are missing or wrong.
- **Intents that never commit** are swept by the Device object's alarm after 1 hour: what they name is deleted if no row and no pack names it.
- **Retries and order** (the VCS rules): same batch ID, the first result; already held, applied; matching prefix, the rest appended; anything else at that position, `layer_diverged` with the node's tail position and hash.
- **The held-hash set** is bounded per Device object (the most recent 1M hashes) and drops a Layer's hashes when it closes. On a miss, the Device object falls back to the Layer's own log index before refusing.
- **Long transfers** are split into requests that each fit: batches are at most 8 MB and the sender shrinks them on slow links; large reads are ranged.

### Reading unpublished content
- Review, `layer take`, Layer rebuilds and the collision radar's "show me" need bytes still in batches. The Device object returns (key, offset, length); the entry handler does the ranged read.

## 6. Layers: ownership, recovery and preparation

### The Layer registry and the Layer generation
- **Collab's Layer registry** is the one authority for which device writes a Layer. A Layer's first batch claims it (the Device object asks Collab once and caches the answer).
- **World holds each Layer's generation.** Every preparation token carries it, and World refuses a token from an older generation. Anything that invalidates preparations raises it.
- **Changing the writer runs as recorded, resumable steps** (Collab keeps the step record):
  1. Collab records the change.
  2. World raises the Layer's generation once per writer-change operation ID (a repeat returns the same generation), sets the Layer **moving**, and acknowledges once that change is sealed. While moving, World refuses every token for the Layer, and the Device object prepares nothing for it.
  3. The old Device object freezes the Layer at its tail.
  4. The new writer is installed: on a take, the new Device object imports the Layer's index as references into the old device's batches (the old object keeps a reference row per importer); on an offline-suffix seal, the suffix becomes the tail.
  5. World installs the new writer and clears moving; Collab marks the change active and the caller is answered.
- **An offline-suffix seal that fails** with `recovery_tail_moved` aborts the operation: World clears moving and keeps the raised generation with the same device installed, and the device restarts the exchange; preparations made before the attempt stay refused.
- `javelin layer take <id>` uses these steps. The old device's later uploads get `layer_diverged` with `writer_moved`, and its unsent records go to its stash.
- Subagents in one Layer share the parent's device and generation.

### The offline-suffix exchange (atomic)
After an unclean start with the node unreachable, the device's surviving local suffix wins (the VCS rule).
1. The device marks the Layer **recovering**; its sender sends nothing else for it.
2. It reads the checkpoint list and the node tail (position, hash) from the Device object, and finds the last checkpoint whose content hash both sides hold.
3. It uploads its suffix after that checkpoint as ordinary batches tagged with a **recovery ID**, validated like any batch but held in a side slot.
4. It sends one **seal**: recovery ID, shared checkpoint, the expected node tail, the suffix's first and last positions, and a hash over the whole suffix.
5. The seal runs the writer-change steps above, with step 4 done in one Device transaction: check the expected tail still holds and the side slot holds exactly the sealed suffix, move the node's tail after the checkpoint into a **node stash record** with its bytes pinned, install the suffix, and record the seal's result.
- A retry with the same recovery ID returns the first result; a changed tail returns `recovery_tail_moved`. An unsealed side slot is swept after 1 day. The node stash record lives 30 days, beyond Layer close.

### Publish preparation
- The Device object **prepares** the frozen request: it confirms every content hash is held, writes the change list to R2 if over 4 KB, computes the folder-deletion intents and the session-record hashes, pins the snapshot's bytes until the action settles (a successful Publish hands the pin to its sealed version, and the Device object releases its copies only after the Indexer acknowledges a live pack replacement or takes ownership of the chunk), and returns a **preparation token** signed with the script's secret: repo, action ID, the signer, the frozen request's hash, Layer, Layer generation, World incarnation, checkpoint, observed base, change-list hash, deletion intents, session hashes, expiry 5 minutes.
- Big change lists are prepared in bounded steps here.

## 7. The World object and Publish

### Rows
- **Path rows:** one per path: folded key, real path, last version that changed it, that version's source Layer, live or deleted, file or folder, and any reservation tag.
- **Folder marks:** per folder, the newest change under it (version, source Layer) and the newest change by any other Layer than that one. Together they answer "the newest change under this folder by anyone but me" in one read.
- **Outcome rows:** every action's final outcome (version number, or the stable rejection with its detail record's hash), bound to the signer and the frozen request's hash. Action IDs carry their creation time; World keeps outcome rows for every action ID newer than its **row horizon** (7 days), and drops older rows only an hour after the action index segment covering them is live.
- **World entries:** gate-fact changes (approvals, withdrawals, check facts, service-key revocations) and Layer generation changes go into the same sealed sequence as outcomes. They apply to every later serial step **at commit**, and the caller is answered once sealed. That is safe because the chain is contiguous: nothing after an entry can be final unless the entry is sealed, so a rebuild keeps both or neither, and a Publish can never be recorded after a withdrawal it ignored.
- **Layer state:** each Layer's generation, its installed writer device, and a **moving** flag (below).
- **Seal cursor, reservations, incarnation number.** The incarnation also lives in R2 as create-only markers (`world/<repo>/incarnation-<n>`), so a rebuild takes the highest marker plus one even if World's storage is gone.

### The serial step (one synchronous transaction)
1. **Was it already ordered?** If the action ID is newer than the row horizon, World's rows alone answer: an outcome row means return it (or wait for its seal if pending). If it is older, World looks it up in the action index before the transaction, then, inside it, checks that the index coverage hasn't changed and that its own rows hold nothing for that ID. An action ID claiming a creation time more than a day in the future is refused.
2. Check the token: signature, expiry, repo, signer, request hash, World incarnation, that its Layer generation is current, that it came from the Layer's installed writer, and that the Layer isn't moving. An expired token whose action has no outcome returns `token_expired`; the client prepares again with the same action ID.
3. **Effective policy, every Publish:** the policy at the latest committed head, sealed or not, decides whether this Publish may go direct or must be gated; the base's policy is used only to prepare the candidate. A change to the policy file needs a passkey approval even on the direct path (forge section 9).
4. **Conflicts:** for each changed path, read its path row and its ancestors' rows; for each folder-deletion intent and each folder or file replaced by the other kind, read the folder's marks. A conflict is a change after the path's reference state by another Layer (the VCS rules; the own-version exemption is decided by the stored source Layer). A reserved path or folder returns `path_busy`, retryable.
5. **Gated Publish, same transaction:** the head (else `candidate_stale`), the request revision, the policy version, the approval, every required check fact and its service key.
6. If clean: assign the next version number; write the path rows, the marks of every touched folder and its ancestors, and the outcome row. A stable rejection writes only its outcome row.
7. The outcome is **pending** until sealed.

### Sealing (the second half of every Publish)
- **One seal in flight.** World picks a **version group**: every outcome and World entry committed since the last group, in order. Before the put it records the in-flight group in a row (first and last sequence, hash). The group is keyed by its first sequence number (`seal/<repo>/<first-seq, zero-padded>`), names the previous group's hash, and is put create-only.
- When the put succeeds, World advances the seal cursor and answers every waiting Publish in that group. The next group is everything committed meanwhile.
- **An ambiguous put** (timeout, crash) is retried verbatim from the in-flight row: read the key back; same hash, done; absent, put the same bytes again. No new group starts before it is reconciled, so the sealed record is always a contiguous chain and a key's bytes never change.
- **Latency depends on R2's put time:** with one seal in flight a Publish waits for at most two puts. The gate measures the end-to-end p95, not the puts alone. **If it misses,** World allows a second seal in flight, acknowledged strictly in order; the in-flight rows and the hash chain already make that safe, and a group never depends on a later one.
- The seal cursor and the pending rows are the durable outbox: after a crash, World seals from the cursor before answering anything.
- Other requests interleave while a put is pending, which is what lets the next group fill.

### Large Publishes (over 10,000 paths)
- Preparation stages them. World then **reserves** in bounded steps (each under about 50 ms), checking conflicts as it goes, and stages the new path rows beside the reservations. Ancestor folder marks are never staged as whole values: each large Publish stages a **mark delta** (its own Layer and, once assigned, its version), and World merges deltas by version whenever it reads or folds a mark, so two large Publishes under one folder never overwrite each other. Only World's serial step sees staged rows and deltas; every outside read follows the seal cursor.
  - **Exclusive** on every changed path and every deleted folder's subtree: any other Publish touching one gets `path_busy`, retryable.
  - **Shared and counted** on ancestor folders: they refuse only a delete or kind change of that folder, so other Publishes elsewhere in the repo go ahead.
- At the end it rechecks the Layer generation and the gate, then commits one small transaction: the outcome row, which is the **visibility switch**. From that moment every read of a reserved path sees the staged row; bounded cleanup steps then fold the staged rows into place, and the outcome row stays until they finish.
- A conflict or `path_busy` releases the reservations at once. An abandoned one (no commit before the token's expiry) is released by World's alarm; expiry never touches a committed one.

### Retention and reads
- Versions and outcomes are read from R2 through the entry handler. World drops version and outcome rows only after the action index segment covering them is live.

### Throughput
- **Per Publish:** about 10 to 15 row reads and 10 to 16 row writes for a typical change list, a durable commit of 5 to 30 ms, and a share of one R2 group put (20 to 100 ms). At 50/s a group holds about 1 to 5 outcomes; at 500/s about 10 to 50.
- The gate measures p95 in-region with uploads, indexing and sealing running (section 18).

## 8. Derived data: the Indexer

- The Indexer follows World's **seal cursor**, so derived data, events and public projections never name an outcome that isn't in R2.
- It processes **runs**, bounded by versions (1,000), time (10 s), content bytes (64 MB) and work units. Per run: one tree pack, one content pack (copying new inline content out of batches, one ranged read per batch; chunks referenced in place), one search segment, one pack-index segment and one **action-index segment** (action ID to outcome, from the sealed groups), keyed by the creation-time range of its action IDs and merged under the same cap as the pack index, so an old-ID lookup reads one or two segments, then new manifests.
- **Snapshots:** the Indexer writes a **World checkpoint** at a sealed sequence when the tail since the last one reaches 10% of the path rows or 10,000 sequence entries (outcomes and World entries, so rejections count), whichever is larger, and keeps the last two. A checkpoint is complete: path rows, folder marks, gate facts, Layer state, writer-change receipts, open reservations and the incarnation. It is built from the previous checkpoint plus the sealed groups in R2, never by scanning World's rows, and split into pack-sized objects (about 200 MB in all for 1M files). The sealed groups before it are folded into run-sized packs that carry the hash chain, then deleted readers-first.
- **Progress:** outputs are keyed by the run's range and written before the cursor advances; a crash repeats at most one run with identical output. Lag is in status, and the gate requires it bounded at 50/s.
- **Heavy units** (blame or symbols for one huge file) run as separate Worker calls fanned out from the run, so they never hold the run back; a unit that doesn't fit the plan's limits is skipped and listed.
- **Free-plan steps:** every bounded step makes at most 40 outside fetches and 900 calls to Cloudflare services, under the free plan's 50 and 1,000 per invocation. The same cap holds for proposal pulls, GC sweeps and moves.

### Packs and lookups
- **One pack format:** immutable R2 objects up to 64 MB, each written with one known-length, create-only put streamed so nothing holds a whole pack in memory, with a block index in a **footer** read by one suffix-range read. Tree, content and proposal packs share it. **Archive packs** are manifests over pack ranges, rewritten at most daily or on demand.
- **Pack index:** sorted segments in R2, each with a footer block index (one entry per 64 KB page). The entry handler caches block indexes in memory; a lookup is one ranged read per segment. Background merging keeps at most about 20 live segments per repo.
- **Search:** trigram segments that record, per posting, the version a file was added in and the version it was removed in, so a file added and deleted inside one run is exact. Segments are merged so a query fans out to at most about 20. The symbol index rides along.
- **Diff, history, blame:** read packs and their indexes.

## 9. Collaboration, events and the build cache

### Collab
- The Layer registry, requests, reviews, threads, check runs, releases and proposals, each change written to R2 within 10 s, with each mutation's final outcome in the record.
- **Collision radar:** Device objects tell Collab only when a Layer first touches a path in a 15-minute window. In memory only; refills after a restart.

### Events, waits, inboxes and webhooks
- **Event log:** each repo's Collab keeps a 7-day log by cursor, bounded by bytes. Versions enter from World's seal cursor, reviews and checks from Collab's writes.
- **Delivery uses the pending-work rule:** Collab keeps "Hub acknowledged through N" and an alarm, and re-sends until the Hub acknowledges. The Hub (one per node, holding the sender's one socket per node, forge section 10; split by user past about 5,000 sockets or 1,000 events/s) fans out to sockets.
- **Inboxes** are rows rebuilt from Collab's records; **webhooks** are driven from the same cursor under the same rule.

### The remote build cache
- Front adapters: Turborepo and Nx HTTP caches, Bazel's HTTP remote cache (Workers can't serve gRPC), an S3-compatible endpoint for sccache, and the Gradle HTTP cache, all through the sender's loopback endpoint.
- Artifacts are R2 objects under `cache/<namespace>/<key>`; claims, deadlines and release-one-at-a-time (VCS section 6) live in Cache objects sharded by key prefix. Entries expire by owner policy (default 14 days unused).

## 10. The local log on disk (left by the VCS round)

One record framing on both sides: a batch's frames are the local log's records.
- **Segments:** each Layer's log is a folder of append-only segment files of up to 64 MB, sealed with a footer (first and last positions, record offsets, whole-segment checksum).
- **Record frame:** magic byte, type, length, position, payload, CRC32C.
- **Types:** save (path, mode, content hash, and the bytes inline, a pointer into the machine's content store, or a chunk list), delete, mode change, checkpoint (position, capture-complete flag, Layer state hash), session-record chunk, hold, release, Layer generation.
- **Torn tail, reclaim and flush:** the VCS rules. Reclaim keeps every record and hash, so a resend can always name content by hash.

## 11. Public sites: the packing format (left by the forge round)

Constraints: under 20,000 files per site on the free plan (chain segments and routing files included), at most 25 MiB per file, the first view of any file at most 256 KB counting every file it needs, no byte-range reads assumed, a signed manifest chain, never any private path, name or hash.

- **Manifest:** one signed file for the latest public version: version, public root hash, previous manifest hash, upstream version, and the routing page list. Older manifests are packed into **chain segments** of up to 1,000 each.
- **Routing pages** of at most 32 KB map path ranges to tree shards: finding any path is the manifest plus one routing page.
- **Tree shards** of at most 32 KB, named by hash, list entries with content hash and piece.
- **Small-file pieces:** files under 64 KB are packed into pieces of at most 128 KB, with piece boundaries cut by **path hash** (a boundary falls where a path's hash meets a target), so an insert changes only its own piece. First view of a small file: manifest, routing page, shard, piece, under 256 KB in total.
- **Large files:** the first 128 KB is its own piece; the rest is in pieces of up to 8 MB, on demand.
- **Reuse and retention:** pieces are named by hash and kept while a retained public version uses them; the CLI keeps as many recent versions' content as fit; older versions stay in the chain as "content not on this site". Forks pin what they pull.
- **Fit check:** refuses with `public_site_full` if the latest version doesn't fit, naming the largest folders.
- **R2 behind an owner domain** (metered, opt-in): the same format in a separate bucket holding only the public projection. The owner pays its reads, which no node counter can see; the CLI says so.

## 12. Outside code changes: the proposal pull protocol (left by the forge round)

- A proposal names the contributor's public site, the exact proposal manifest hash, and the exact upstream public manifest it was based on.
- **On acceptance for review,** Collab records a proposal row and pulls it in bounded steps from its alarm, under the free-plan step cap:
  1. Fetch the proposal manifest and check it against the contributor's node key from the directory. Check the claimed base against the upstream's own signed public manifest chain.
  2. Walk only tree shards that differ between that base and the proposal; additions, edits and deletions are explicit.
  3. Fetch only pieces with content the upstream lacks, verify every hash, and write a proposal pack.
- **Limits:** 256 MB and 10 minutes by default (owner policy); over them, `proposal_too_large` and nothing kept.
- The request becomes reviewable only after the pack and change list are pinned. Accepting it publishes through the normal gated Publish.

## 13. Durability, rebuilds, restores and backups

### Exposure windows
| What | In R2 |
|---|---|
| Publish outcomes | before the result is final |
| Control records (roles, revocations, purges, pins, audit) | before acknowledgement |
| Content (batches, chunks) | before acknowledgement |
| Device acceptance journals, Collab records | within 10 s of a durable row |
| Hub, Cache, radar | soft state, rebuilt or refilled |

### Rebuilds
- **World:** the latest checkpoint plus the version groups after it, in sequence order; rehydrate the last 7 days of outcome rows from the action index before serving; write the next incarnation marker. No outcome is lost and no number reused, because every final outcome is already sealed.
- **Device:** its latest snapshot plus its acceptance journal, then a resync with the device, which still holds every record (VCS reclaim keeps records and hashes); bytes it reclaimed are found by hash in its batches and chunks.
- **Collab, Control, Indexer:** snapshot plus records; the Indexer resets to its last complete run. Hub inboxes rebuild from Collab.
- **After any Control rebuild,** apply the purge journal and fetch the forge revocation file before serving.
- Point-in-time recovery is not part of the design: rebuild from snapshot plus records is the one repair path, on Cloudflare and on a local node alike.

### Backups and restores
- `javelin node backup <destination>` copies R2 records incrementally to another place the owner controls (another account's R2, any S3-compatible bucket, or a folder on the owner's computer), up to an explicit **cut**: a manifest naming each repo's last sealed group, Control's last record, and each journal's last position. The cut is taken **per repo** under a brief fence: only that repo's World and Collab, and the Device objects with open Layers (the Layer registry lists them), pause, drain pending seals and journal flushes, record the cut and pin its objects, then resume; an idle object's journal is already complete in R2. The copy then runs unfrozen.
- **Purges reach every backup at once:** Control writes each purge record to every registered backup destination when it records the purge, not at the next backup run, so a destination's purge journal is always current. Its bytes are removed from the destination at the next run.
- **Restoring a cut:**
  - If the cut is verified as the node's complete current tail against the live node's own sealed chain, it resumes under the same repo IDs; the old node is fenced read-only before the comparison and stays fenced until the restored node is active.
  - Otherwise, including when the live node is gone and nothing independent proves its final tail, each repo is restored under a **new repo ID**, as a separate history, so no version number acknowledged after the cut is ever reused. The old ID redirects to the new one with the cut's head named.
  - Either way, every session and delegate is voided, the destination's purge journal (always current, above) and the forge revocation file are applied, nothing is served until that is done, and the owner confirms the member list with a passkey before anyone else is served.
- It runs on the deployer machine on a schedule, or on the owner's touch.

## 14. Garbage collection

- **Roots:** every version's trees and published content (unless purged); every open Layer's records and session records; Layers closed less than 30 days ago; node stash records (30 days); pinned preparations until their action settles, and published content until the Indexer acknowledges it; open upload intents; open proposals; the latest backup cut; build-cache entries inside policy.
- **Owners:** each Device object owns its batches and unpublished chunks and deletes one only if no root it knows of needs it and the pack index doesn't name it; reference rows (per importer after a take, per stash) keep shared batches alive. The Indexer owns packs and segments, and a chunk referenced in place by a pack passes to the Indexer's ownership.
- **Readers first:** a pack or segment is retired only after a manifest without it has been live for 1 hour, beyond the 10 s manifest cache and the longest read.
- **Mechanics:** object alarms are set only when a Layer closes, a proposal closes, a take or stash expires, or a merge finishes. R2 lifecycle rules only abort stale multipart uploads.
- **Purge** (`javelin purge <hash>`, maintainers with a passkey):
  1. Control writes the purge record and pushes it. From then on every node-mediated read and every new upload of that hash is refused.
  2. Owned copies are replaced: packs are rewritten without it, and batches and chunks holding it get verified replacement objects. Readers are switched to the replacements (Device index rows point to the new batch key in one transaction) before the old objects are deleted.
  3. Public sites remove it through the forge's withdrawal and purge protocol (forge section 7), with its "activated" and "removed" states.
  4. The hash stays with a "purged" mark so history still verifies. Rebuilds and restores apply the purge journal before serving.

## 15. Moves and upgrades

### Moving a node to another account
1. Deploy the new node, empty, under a new node key, in the chosen jurisdiction.
2. **Copy first, fence late:** copy R2 records bucket to bucket while the old node works; repeat until the delta is small.
3. **Fence** the old node read-only (`node_moving` with the new address), drain pending seals and journal flushes, and copy the final delta up to a cut.
4. **Rebuild** every object from snapshots and records, then check each repo's version count, head hash and root hash against the old node.
5. Bump the directory entry with the owner's passkey and both node keys (forge section 5). The old node stays read-only for 30 days.
- Agents keep saving locally through the fence. A large repo's rebuild writes about one row per path; on the free plan the CLI states first how many days of row allowance it needs.

### Moving one repo
- The same steps for one repo's records; the old node keeps a redirect for the repo ID.

### Upgrades
- Signed bundles deployed by the owner's CLI. Objects migrate their rows on first wake in bounded steps; R2 record formats are versioned and never rewritten. The entry handler speaks the current and previous protocol; older clients get `upgrade_required`.

## 16. A node on the owner's own computer

- `javelin node serve` runs the same bundle on Cloudflare's open-source Workers runtime, with object storage on local disk and a folder in place of R2. Same protocol, checks and rebuild path.
- Durability is the owner's disk. Status shows "self-hosted: back up with javelin node backup".

## 17. Budgets and cost

Cloudflare list prices as of December 2026, rounded; the CLI shows the owner's month so far.

### Free plan (per account)
| Limit | Free |
|---|---|
| Worker requests | 100,000 a day |
| Durable Object requests | 100,000 a day |
| Rows written / read | 100,000 / 5M a day |
| Durable Object duration | 13,000 GB-s a day |
| Durable Object storage | 5 GB per account (per-object cap: fresh-account test) |
| R2 | 10 GB, 1M writes, 10M reads a month; needs a payment method on file |
| CPU | 10 ms per Worker request; 30 s per Durable Object request |
| Subrequests | 50 outside and 1,000 to Cloudflare services per invocation |

- Workers and Durable Objects on the free plan fail closed at their limits and never bill. **Only R2 can bill.**
- **Free mode:** the node counts its own R2 writes, reads and stored bytes (Control leases budget to objects in blocks) and refuses with `quota_exceeded` before 90% of an allowance. It can't see other R2 use in the same account, so it is a budget, not a guarantee; the CLI says so. Free mode also uses a 10 s send window.
- **What a free account carries:** one active repo with a few agents on one machine for a working day (about 3,000 batches, their intent and batch rows and alarms, under half the daily rows; about 3,000 R2 writes of R2's 33,000 a day, plus the read-backs), and repos of a few GB. Capacity is planned against 1 GB per object until the fresh-account test confirms the cap.

### Workloads (estimates)
| Workload | Shape | Plan | About |
|---|---|---|---|
| Solo | 1 machine, 5 agents, 8 h a day, 50 Publishes a day | free | $0 |
| Team | 10 machines, 100 agents, 8 h a day, 2,000 Publishes a day | Workers Paid | $25 to $40 a month |
| Stress | 50 Publishes/s every working hour, 22 days | Workers Paid | $450 to $650 a month |
- **Team:** the $5 plan; batch writes about $7; upload-intent rows, alarms and deletes about $2; Device and Collab journal flushes about $3; chunk writes, build-cache artifacts and reads about $5 to $15; Session checks and object requests about $3; duration about $5; storage a few dollars, growing with history.
- **Stress:** World rows written about $270 to $460; seals about $30 to $100 (one in flight, 1 to 5 outcomes per group); retention deletes of outcome rows (billed as rows written) about $30; Session checks, requests and duration the rest.
- The gate's 50/s for 10 minutes costs cents.

### What grows the bill
- Machines saving, Publishes, large-file chunks, build-cache artifacts, reads and searches, and stored content. Never agents per machine or files per save.
- An idle repo bills only its stored bytes: no alarms without pending work, sockets hibernate.

## 18. Proof gate (before GA)
- **Publish:** 50/s for 10 minutes from 100 agents on 4 machines with uploads, indexing and sealing running, p95 under 250 ms in-region; 500/s for 1 minute; Indexer lag bounded.
- **Sealing:** a crash or timeout at every point of a group put, including with new outcomes committed meanwhile, leaves a contiguous sealed chain whose keys never change bytes; a retry never sees an unsealed result; a rebuild loses no outcome, gate fact or generation change.
- **Old retries:** an action retried after its row is dropped returns its first outcome, never a second version; a manifest change during the lookup is caught.
- **Billing:** the gate reports queue age, every billable operation and p95 together for the Publish run.
- **Uploads:** 100 agents on one machine: one request, one batch write and one row per window; a wrong hash or missing content is refused and nothing points to it; GC never deletes content named by an open intent.
- **Authority:** revocation, role downgrade, roster change, forge-file revocation and a parent's session end each stop the device's and its delegates' next request once its Session acknowledges; nothing admitted earlier commits after 30 s; a 5,000-device roster change completes in bounded steps; a crash mid-push resumes.
- **Idle pending work:** an alarm handler that fails every retry still leaves a future alarm, and the item is delivered.
- **Policy:** a Layer based before the head adopted required review can't publish directly.
- **Gate race:** an approval withdrawn during a gated Publish either blocks it or lands after it, including while the withdrawal is still sealing, as read from the sealed record.
- **Create-only puts:** a second put to an existing key through the Workers R2 binding is refused (`If-None-Match: *` or its binding equivalent), tested on a fresh account before anything relies on it.
- **Conflicts:** another Layer adds `d/new`, this Layer edits `d/a`, then deletes `d`: conflict. A Layer never conflicts with its own Publishes after their rows are dropped.
- **Large Publish:** a 100,000-path Publish blocks no other Publish for more than 50 ms, Publishes elsewhere in the repo proceed, a concurrent delete of a folder it adds into gets `path_busy`, and reads during its cleanup see the committed rows.
- **Writer changes:** after a take or an offline-suffix seal, every older preparation is refused, the old writer can't prepare while the Layer is moving, a failed seal reopens the same device under the raised generation, and a crash at every step resumes.
- **Two large Publishes** under one folder both keep their marks; a later delete of that folder conflicts with both.
- **Ownership handoff:** a published chunk survives until the Indexer owns it or has a live replacement, even with the Indexer far behind.
- **Rebuilds and restores:** a World rebuild keeps every final outcome and reuses no number; a backup cut is consistent across World, Device and Collab; an older cut, or one with no proof of the final tail, restores under new repo IDs; a restored node serves no revoked device and no purged byte, including a purge made after the cut while the source node was gone; a World rebuilt after its storage is lost takes a fresh incarnation and answers old retries.
- **GC and purge:** content a take, stash or rebased tail still needs survives; a reader holding an old manifest still reads; a purged hash is refused at once and gone from owned copies.
- **Indexer:** killed at every step, it repeats at most one run with identical output; a file added and deleted inside one run is never a search hit.
- **Move:** a 1M-file repo moved between accounts while agents work, no lost save, matching hashes.
- **Public site:** the 100k-file repo's latest version fits under 20,000 files with its chain; first view under 256 KB in total; one insert changes one piece.
- **Proposal pull:** reviewable only after pinning; a forged base is refused; an oversized one keeps nothing.
- **Free mode:** the solo workload stays inside every allowance; at a limit, the right error.
- **Local node:** the same suite on `javelin node serve`, except throughput, which is reported.

## 19. Questions for the owner

### Question N1
Enabling R2 requires a payment method on file in the Cloudflare account, even to use only its free allowance. May the design assume R2 on every Cloudflare node?
- Without R2, bytes would live in Durable Object storage: 5 GB per account and 1 GB per object on free, and a second storage path.
- Free mode keeps a free node inside R2's allowance for the node's own use.
- **Recommendation: yes, R2 everywhere.**

## 20. Cut list
- One object per repo for everything, and one per Layer.
- Bytes in object storage.
- Any object on the content read path except the Session check.
- Point-in-time recovery as a repair path; rolling back a World.
- Full archive packs on a schedule; a separate Proposal object.
- Session grants as a separate credential.
- Per-repo jurisdictions within one node.
- Server-side merging of file contents.

## 21. Deferred
- **CI round:** the gated queue's mechanics, check results keyed by tree, the trusted builder for the shared build cache.
- **Measurements:** per-Publish time with one seal in flight; streaming-hash CPU per MB in the entry handler; the free plan's Durable Object CPU limit; search segment sizes; the Hub ceiling; bucket-to-bucket R2 copy across accounts.
