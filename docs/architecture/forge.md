# Javelin forge architecture (javelin.codes)

Locked 2026-12-11 (Draft 7; owner answered section 13). This is the end state: thousands of developers, with agents doing most of the work, using javelin.codes every day instead of GitHub.

## 1. Goals and boundaries

### Goals
- **Agents first.** Every action has a CLI command with JSON output, idempotent action IDs, stable error codes and resumable event cursors. The website is for people to watch, steer and approve.
- **Javelin spends nothing.** Zero spend is the hard limit; a 20,000-device month on free tiers is the capacity target, and section 13 holds the one owner decision block. Nobody pays Javelin. The forge's cost must not grow with code, history, Publishes, page views of repos or agents per developer.
- **The forge never stops development.** With javelin.codes down for days, every known device keeps working on its repos.
- **An owner on a free Cloudflare plan is never charged.** Strangers reach only static files; the node's own address is kept to insiders (section 5).
- **Fast.** Pages load from the edge, and repo data comes straight from the node or the repo's public site, never relayed through Javelin.

### Boundaries (locked)
- Javelin runs javelin.codes on Vercel, with Convex as its database.
- Javelin never holds repo data or the owner's Cloudflare token.
- Every repo lives on a node in the owner's account or on their own computer.
- No per-agent identity: agents act with their owner's device or a delegate of it.
- Nothing from Git or GitHub.
- Javelin never runs agents. CI is a later round.

## 2. The core idea

The forge keeps four small things:
1. **Who people are:** accounts, passkeys, devices, orgs and teams.
2. **Where owners live:** each user or org maps to its node addresses and node key, with no repo names. For each user it keeps a list of owner IDs they belong to, so a new device can find its nodes.
3. **Opt-in public listings,** for discovery.
4. **Signed static files with public data only:** forge keys, the revocation file, public directory entries (public site address and node key) and doorbells for public repos. Private data (front addresses) is served only through signed-in lookups (a device certificate, or a delegate certificate with its parent's device certificate for owners in its scope), which devices cache for outages. Rosters go straight to nodes (section 4).

Everything else lives on the repo's node, in the owner's account: code, history, Layers, requests, reviews, checks, threads, releases, audit log, inboxes and search. The browser loads the web app once, looks up the owner, then talks to the node (insiders) or the repo's public site (everyone) directly.

## 3. Where each job runs

| Forge (Javelin) | Node (owner's account) | Public site (owner's account) | Device (CLI or browser) |
|---|---|---|---|
| Accounts, passkeys, devices | The repo and every repo action | The public view of public repos | A device key that signs requests |
| Device certificates (renewal is one small read) | Sessions, the ACL, revocation, pinned owner passkeys | Static files only, no code runs | Delegate certificates for sandboxes |
| Orgs, teams, signed rosters | Requests, reviews, checks, threads, releases | Public threads and proposals | The owner's full Cloudflare token, behind user presence |
| Owner directory, owner-ID lists | Inboxes, activity, audit log, webhooks | | Local index of inboxes and activity; public-site deploys |
| Listings, doorbells | Passkey checks for human actions | | |
| Account email | | | |

## 4. Identity and credentials

### Devices, certificates and delegates
- Each device (a CLI install or a browser profile) makes its own key pair. In browsers it is a non-extractable WebCrypto key.
- After sign-in the forge issues a **device certificate**: the device key, user ID, device ID, class, issue time and minting epoch, signed by the forge, valid 7 days. Devices renew when 2 days remain. Renewal accepts only an unexpired certificate: a function checks it against the forge's own copy of the revocation file (one small read) and signs. Renewal, minting and re-issue follow the minting rule (below); existing node sessions cover outages.
  - A device with an expired certificate (idle over 7 days, or a headless agent box) re-issues with a request signed by its device key, at the cost of one read of its device record plus the renewal read, with no human.
  - The function signs with a renewal key that the offline root key certifies and that rotates monthly, so the root never sits in the function host.
- **Delegates for sandboxes:** a cloud sandbox, container or CI job running an agent gets a **delegate certificate**, signed by an existing device, not the forge. It names the sandbox's key, the owner IDs and repos it may touch, the agent class and an expiry of at most 24 hours. A delegate is not a new session: it rides its parent device's live node session, with scope no wider than the parent's, dies when the parent is revoked or its session ends, and can't delegate further. So delegates keep working through a forge outage for as long as the parent's session lives.
- **No bearer tokens.** Every request to a node carries a signature over the node key, the method, the operation, the body hash, the action ID and a timestamp. A malicious node can't replay it elsewhere. The node removes duplicates by signer and request digest.

### Human actions need the node to see a passkey
- **Agent class** (CLI devices and delegates) can save, publish within policy, open and update requests, and comment. **Trusted check facts** come only from service keys the policy names, never from a device or delegate, so an agent can't pass its own checks.
- **Human actions:** approving a revision, changing roles or policy (including any Publish that touches the policy file), service keys, node moves and adding devices. Each needs a passkey assertion made for that action.
- **The node checks it itself:** the challenge is a hash of (action, its target such as the revision or the candidate tree, the policy version, the node key, the action ID). The node verifies the assertion with origin and relying party exactly `app.javelin.codes`, during a forge outage too.
- **The node pins every member's passkeys:** owners' passkey keys are installed with the Cloudflare token at node creation. An invite is signed by the node, names a role no higher than the inviter's and an expiry, carries the node's key (so accepting it pins the node with no first-contact trust in the forge), and has a one-time secret in the link's URL fragment, which the inviting maintainer delivers outside the forge (in chat, say); the node pins the passkey that presents it. Invite time is the one remaining first-contact trust, as for the node key (section 5). A new passkey for a user is added only by a signature from that user's own pinned passkey, or from a pinned member of strictly higher role (for an owner: another owner, or the Cloudflare reset). It is recorded in the audit log, and the user's existing devices are notified.
- **Devices need a pinned passkey too:** a node admits a new device key for a user only with that user's pinned-passkey assertion over (user ID, device keys, timestamp).
  - The node key is left out of this one challenge, so a single touch travels with the certificate and admits the device on every node the user belongs to.
  - A replay admits only that device for that user, and a node remembers device keys it revoked, so it can't re-admit one.
  - A node accepts the assertion for a first admission only within 45 days of its timestamp; joining a new node later needs a fresh touch.
  - One touch can cover several device keys, so headless agent boxes aren't stranded. It covers silently only keys that the user's own personal node (whose key their passkey signed) reports as admitted in a node-signed list, judged from the client's pin, never from any node's role claim. Every other key, including keys vouched by org nodes, is shown by fingerprint for explicit confirmation.
- **Approvals count people:** a policy that needs N approvals counts distinct people, not passkeys.
- **Rosters go straight to the node:** an org owner's client sends each signed roster change (with a rising version) directly to the org's node, which is the authority and never accepts an older version. The forge's copy is for discovery only.
- So a forged certificate, roster entry or passkey gets nothing: a compromised forge can't read private code, publish, approve, change policy or repoint a node.
- **The web app is trusted code:** whoever controls app.javelin.codes could ship a page that uses an enrolled browser key and shows a human one thing while they sign another. So the compromise guarantee above covers the forge's API and database, not the app. App releases are built reproducibly, signed with credentials separate from the forge's API and database, and published with their hashes; the CLI can show any challenge's contents for those who approve from a terminal.
- **Final root:** whoever can deploy the node (the Cloudflare account) can reset its pinned owner list. That is how a sole owner who lost every passkey gets back in.

### Enrolling devices and recovery
- The first device of a new account signs up with a passkey. An email link alone only verifies the address.
- Adding a device needs a passkey on an existing device or a recovery code. Recovery codes are issued at sign-up. Losing every passkey and code: email recovery waits 7 days with notice to every device. Recovery codes and email recovery restore the forge account only; node access returns through the signature of a pinned member of strictly higher role (for an owner: another owner), or the Cloudflare reset. Orgs can require passkey-only.

### Sessions and outages
- A device first reaches a node with its forge certificate. The node records the device key under its ACL and grants a repo-scoped session that the device renews with the node directly, for up to 30 days, without the forge.
- **During a forge outage** existing node sessions keep working until that fixed expiry. Local revocations apply at once. New sessions, new members and privilege increases need fresh forge state: a revocation file under 24 hours old. Remote revocations made at the forge during the outage take effect when the node can fetch them. This is stated as the trade.
- **After 30 days** with no fresh certificate, the session grants nothing, reads included.
- **A node waking from idle** fetches the revocation file before renewing any session, when the forge is reachable.

### Revocation
- **At the node:** maintainers revoke a user, device or delegate; it applies at once, open WebSockets included. This is the emergency path.
- **From the forge:** one small signed revocation file (not sharded) with a timestamp, a rising generation number and the revoked devices of the last 45 days (sessions last 30, plus margin). Roster changes go straight to nodes (above), not here.
  - **Fetching:** a node fetches it lazily, on the first request or before the first outgoing WebSocket event more than 60 seconds after its last fetch, with no timer. A node never accepts an older generation, and a stale file doesn't stop existing sessions.
  - **Publishing:** revocations are published at once, outside the deploy batching. The forge re-signs the file every 30 minutes even when nothing changed.
    - **Routine re-sign:** changes only the timestamp and keeps the generation and log position, adds no revocation entry, and is published like any activation; nodes accept the same generation with a newer timestamp. It runs under the writer lease and writes the copy only if the log position still matches and the commit mark is clear.
    - **Pruning re-sign:** dropping entries past 45 days is a logged generation change on the writer path (lease, commit mark, copy refresh), done at the first re-sign after an entry ages out.
    - **Its own Worker:** the file has its own Worker and hostname, apart from the directory and doorbell shards, so their batched deploys never hold it up.
  - **Minting** reads the forge's own signed copy, which the forge re-signs without the static host. It pauses while a revocation waits to be committed to the log, until that copy includes every committed revocation, and whenever the copy is over 1 hour old. The copy, the log position it includes, a commit mark (written before each log append) and the restore cutoffs (below) are one record, so renewal stays one small read.
  - **Restore cutoffs:** each certificate carries a minting epoch. A restore takes an epoch above the last one issued and records, for every older epoch with certificates still valid, the strictest export time seen; both live in the log's Durable Object and are copied into the minting record, and entries drop once their certificates expire. Every forge endpoint that accepts a device certificate (renewal, private lookups, and the parent certificate on delegate lookups) refuses one issued after its epoch's cutoff; existing node sessions keep their outage rules. A refused renewal falls through to re-issue at once (one device-record read): a device in the export gets a new-epoch certificate, and a device enrolled after it enrols again.
  - **Who writes:** one revocation writer at a time, under a short lease (seconds, separate from the activation lease) that the log's Durable Object grants itself, with a rising number and a deadline. The writer sets the commit mark, appends, refreshes the copy and clears the mark.
    - The log checks the lease number and deadline in the same transaction as each append, so an expired lease's append is refused even if it arrives first. Granting a new lease raises the floor at once, and the Convex record refuses updates stamped with a lower number.
    - A mark left by a dead writer is cleared by the next lease holder, whichever comes first: a new revocation, crash replay or the 30-minute re-sign. Renewals stay one small read and are refused until then. That holder reads the tail, refreshes the copy, then clears the mark.
  - **Target:** 2 minutes for nodes with active traffic, assuming no unsettled activation; one adds at most a lease term plus fencing (section 7).
- **Restore safety:** every revocation change is first committed to a signed append-only log outside the Convex database, and only then published and used for minting. The log is one Durable Object in the forge's Cloudflare account that accepts an entry only with the next sequence number; an append is a storage write, not an activation. One publisher at a time publishes the latest committed state under the activation lease (section 7). After any crash or restore, the forge replays the log before minting or re-signing, so it never republishes older authority under a newer number. The log keeps permanent device-revocation records, so a revoked key still fails re-issue after it ages out of the 45-day public file; only the public file is pruned.

### Service keys
- CI runners, webhook receivers and bots get node-local service keys: created by an owner with a passkey, scoped to one repo and named actions, and revocable at the node.

### Cloudflare tokens on owner devices
- The full deploy token is stored in the OS keychain behind user presence (Touch ID or a password), so an agent on that device can't use it unattended.
- Public-site deploys use a second token scoped to the owner's public-site Workers (the CLI adds each new one to the scope when it creates it). A Worker editor token could still add bindings, so:
  - the repo's Durable Object verifies the signature on every call, including calls from bindings, and the stable script's secrets belong to that script alone, so a binding gains nothing;
  - the token is never put on the node;
  - unattended deploys run only on a **deployer machine**: a dedicated machine the owner marks, running no agent workloads and never a developer machine, where a small owner-operated service deploys, so the VCS rule against always-on processes on developer machines holds. On any machine that runs agents, the token sits behind the presence gate, so the public view updates on the owner's next touch, batching every pending generation;
  - if per-Worker scoping fails the fresh-account test (run before this design is built), the token is always presence-gated, every public update needs a touch, and the proof line about the scoped token is dropped.

## 5. Owners, nodes and the directory

### The directory
- An entry maps a user or org to the front address, the address of its public-site index, the node public key and a version number. The owner signs changes to the node key with a passkey, so a compromised forge can't repoint an owner to a hostile node. Clients pin the entry as a whole (owner ID, front address, index address, node key, the owner's passkey public keys signed by the node key, and version) and check it all before sending a request. They never accept a lower version. A routine front rotation or index-address change is signed by the pinned node key. A new node key needs a signature from one of the pinned owner passkeys. If the node key and every owner passkey are lost together, members re-pin by comparing the new fingerprint out of band. **First contact** trusts the directory entry; owners and members can compare the node key fingerprint (`javelin node fingerprint`) out of band, and org policy can require that.
- Repo names, private or public, resolve on the node. Creating a private repo doesn't touch the forge. Repo IDs are permanent; renames and transfers keep redirects on the node.

### Who gets the front address
- Only insiders get it: the owner, members of that org, and devices holding a node-signed invite, which carries it. Everyone else gets only the public site address.
- This is best-effort protection on the free workers.dev endpoint. A leaked address can be called by anyone, each call counts against the owner's Worker requests, and rotation stops future drain but can't restore a day's spent quota. Owners who need stronger protection put a domain in front with Cloudflare's rate-limit rule, which filters before the Worker runs; its counters are regional, so it cuts drain sharply rather than guaranteeing a budget. Domain mode turns off the front's workers.dev route, leaving the domain as its only public route.
  - **Rotation:** the repo's Durable Object class lives in a stable script with no public route. A thin front Worker with a random 128-bit name forwards to it through a service binding. Data never moves.
    - **Steps:** `javelin node rotate` follows the fencing steps (section 7) under the account gate: record the rotation, deploy the front under a new name and confirm it serves, publish the signed directory entry and read it back, send the new entry to every session with an open socket (delegates included), then delete the old front. Rotation needs the forge, so it waits while the forge is down.
    - **Quota exhausted:** when the node can't answer, the owner's CLI (with the owner's touch, no node call) deletes the leaked front through Cloudflare's API, records the replacement name locally, and deploys the replacement in the freed slot. After the reset it reaches the node through the replacement, reconciles the rotation record under the account gate, and publishes the signed directory entry. Crash replay adopts or deletes an unrecorded replacement.
    - **Who learns the new address:** any other client, delegates included, refreshes the signed entry from the directory when its front fails; a device holding only the old address waits while the directory is down.
    - **Worker settings:** every front, including rotated ones, sets preview_urls = false. The stable script sets workers_dev = false and preview_urls = false, with no routes; a fresh-account test confirms it is unreachable.

### Creating the first node
1. `javelin node create` opens Cloudflare's OAuth consent screen (public OAuth client with PKCE). It needs a fresh-account test of the callback, scopes and the scoped public-site token; an API token is the fallback.
2. The CLI deploys the stable script with one Durable Object class (each repo is one instance, so a new repo needs no deploy), the front Worker, and the public site. It generates the node key, stores it as a Worker secret, and signs the directory entry with the owner's passkey.
- **Org nodes** live in an org-owned Cloudflare account, and at least two org owners hold deploy grants.
- **Self-hosted nodes** on the owner's computer need an HTTPS address and valid CORS for browser access. Otherwise members use the CLI.

### Upgrades, moves and loss
- **Upgrades:** new node versions are signed bundles that the owner's CLI deploys. How long old protocol versions stay supported is set by the upgrade policy.
- **Moves:** the old node is fenced read-only, its state copied, and the directory entry bumped, with a passkey signature and both node keys.
- **Lost node key:** the owner passkey-signs a new entry.
- **Deleted node:** the directory marks the owner gone, and forks keep their own copies.

## 6. Free-plan limits, stated plainly

- A free Cloudflare plan suits a small repo with a few agents. Durable Objects on the free plan allow about 100,000 requests a day, 5 GB per account and 1 GB per object, and one repo is one object; the node round sizes the rest.
- At the limit the node refuses with `quota_exceeded` and the reset time; at the Workers request limit Cloudflare answers instead, and the CLI maps that error to the same `quota_exceeded`. Agents keep saving locally under the VCS offline rules.
- Nothing Javelin publishes lets strangers spend the budget: anonymous and outside traffic goes to static files only, except a leaked front address (section 5).

## 7. Public repos

### The public site
- A public repo's public view is a **static site in the owner's account**: one Worker per public repo that serves only static assets, created by the CLI when the repo first goes public. A small index site per owner maps repo names to these addresses. Cloudflare serves static-asset requests free and unlimited, and runs no code for them. Each public site has workers.dev on and preview_urls = false. A free account allows 100 Workers; the stable script, the front, the owner index and two spare slots for rotation and fencing use 5, so the rest is the number of public repos per free account, stated by the CLI.
- **Signed public manifest:** the site holds a projection with only public objects and metadata. Private paths, their names and hashes, session records and live Layer activity never appear. Each public version has a manifest signed by the node: the public tree, the previous public version and the upstream version it maps to. That forms a public hash chain that visitors verify and forks pin.
- **Bounds:** the first view of any file fetches at most 256 KB, and larger files load the rest on demand (byte-range reads aren't assumed); the whole deployment, retained packs and thread snapshots included, stays under 20,000 files on the free plan, which must fit a 100k-file repo with typical file sizes; a repo that doesn't fit is told so at publish. The packing layout is the node round's.
- **What updates it:** the public frontier moving (delay and embargo included), and public thread or proposal changes. A deployer machine, or the owner's next touch, deploys the latest generation under the lease, batched to at most one deploy a minute. Public-site deploys are not a sender start reason. Updates are eventual; the site shows "public view as of T", and the node shows owners which changes await a deploy.
- **One activation rule (every static deploy: public sites, the revocation file, and the forge's directory and doorbell shards with their map):**
  - Each activation targets an uploaded version of a Worker whose name is never reused. Uploads are content-addressed and repeatable, so they run before the lease.
  - The lease lasts 5 minutes and covers only the activation. It lives beside the pending record in one object: the node for a public site, and the log's Durable Object for the revocation file and the forge's shard Worker (separate records, not sequenced entries, so they need no writer lease). Each lease has a rising number and a deadline.
  - At lease start the publisher checks that the uploaded version is still the latest desired revision, records the activation as pending, sends it and confirms it; the lease ends at its term no matter what. The record is created only with the current lease number before its deadline and only if none is pending on that Worker, and is cleared only in one transaction that checks the current, unexpired lease and that the record still names the activation being confirmed or fenced, so a paused publisher can't overwrite or clear a successor's record.
  - An activation is settled when Cloudflare's active-deployment list shows it, or when its Worker is confirmed deleted. Cloudflare promises no deadline for an unconfirmed activation, so nothing waits on one: one still unsettled a lease term later is fenced by replacing its Worker, and a late activation then has nothing to land on.
  - **Fencing** runs in recorded steps, each safe to redo after a crash: record the old and new Worker names and the address; create the new Worker (in the spare slot) with the latest state and confirm it serves; repoint the address and read the change back; then delete the old Worker. A lost response is resolved by reading back, never by guessing. The address is the owner index for a public site (itself an activation under this rule), the directory entry for the owner index, and the forge's custom domains for the revocation file and the shard Worker. Shard files carry versioned names across splits and deploy together with the map that names them, so the map's stable hostname always serves a map whose shards are live. A reader that finds its shard missing refetches the map and retries if the version advanced.
  - Fences and front rotations share one gate per owner account, kept on the node; each holds it until its cleanup completes, and a repo fence holds it through any index fence it triggers, so they always fit the two spare slots. Creating a Worker needs the full token, so fencing a public site or owner index waits for the owner's touch; until then that repo's deploys stay pending and the site keeps its last settled state. An index fence also repoints the directory entry, so it waits while the forge is down. The forge fences its own Workers unattended.
  - Any later publisher first settles or fences the pending activation, then deploys the latest revision if it differs from the live one (the generation, plus the signing timestamp for the revocation file), so a newer file is never replaced by an older one.
- **Withdrawal and purge:** `javelin withdraw` (a path) and `javelin purge` (a hash, under any path) bump the generation, wait for the lease, and deploy in the foreground with every pack holding the removed bytes rebuilt and no old packs kept. Version URLs are off and Javelin never rolls a public site back. Status reports two states: **activated** (Cloudflare's active version confirmed, with every older activation on that Worker settled or fenced under the activation rule) and **removed** (activated, plus the propagation window, with probes of the old URLs returning nothing). If that can't be verified, removal stays pending. Copies already downloaded stay public.

## 8. Outside contributions and posts

- **One path for everything an outsider writes: a signed post.** An issue, a comment or a code change is a signed post from the outsider's device.
- **Where posts live:**
  - **Code changes** live on the contributor's own public site: `javelin fork` pins an exact public version, the contributor's agents work on their own node, and the change is published there. A contributor without a node uses the normal fork on a free Cloudflare node or on their own computer.
  - **Issues and comments** are small. The post itself rides in the doorbell, up to 8 KB (pending owner approval, question 3). Outsiders post only to public repos, so this text is public by the poster's choice. It would be the one thing Javelin holds briefly: until the upstream node acknowledges it, or 7 days. Without approval, doorbells carry pointers only, and an outsider posts from their own node.
- **The doorbell:** the forge records a tiny doorbell (post address or body, contributor ID, repo ID) under per-account and per-repo caps, with lower caps for new accounts, and writes it into the public repo's static doorbell shard. The upstream node, or a member's sender, reads its shard every few minutes while the repo is active; static reads are free. Doorbells expire after 7 days. Each shard is capped at 1 MB and each repo at 64 KB within it. A full repo or a full shard returns `doorbell_full` with a retry time, and a shard that fills is split at the next shard deploy, so neighbours are blocked only until then; readers find their shard from a small signed shard map deployed with the split, with a rising version that readers never accept lower (its last issued version survives a restore, section 14). Doorbell bodies are left out of the forge's daily exports.
- **Bytes move on acceptance:** when a maintainer or policy accepts a code post for review, the upstream pulls its objects under byte and time limits, verifies the hashes, and pins them. Review then survives the contributor going offline.
- **Controls:** per-account caps, invite-only mode and a block list. Outsiders never reach the owner's Worker.

## 9. Policy, review and checks

- **One gate per repo,** from a policy file read from the base version. Any Publish that changes the policy file needs a passkey approval, even on a private repo with direct Publish.
- **Defaults:** private repos publish directly. Public repos publish by request with required checks and one human approval. Owners change both.
- **Approval binds to** the request revision (its change list) and the policy version. A base move alone doesn't need a new human approval.
- **Trusted checks bind to** the check identity and the exact candidate tree: the current base plus the change list.
- **Gated Publish:**
  1. The node prepares the candidate and runs or collects checks outside the serial step.
  2. In the serial step it checks, at once: the head, the current policy version, the request revision, that the approval is still valid, that every required check fact is still valid (its service key not revoked), and the VCS conflict rules.
  3. If all hold, it appends. A moved head returns `candidate_stale`, retryable and not cached as the action's final result, so the same frozen action ID retries. A withdrawn approval, changed policy, changed revision, invalid check or structural conflict returns a stable result: `approval_withdrawn`, `policy_changed`, `revision_changed`, `check_invalid` or `conflict`.
- **End state for busy repos:** an ordered queue on the node, where each gated candidate is built on the one ahead of it, so checks don't restart on every head move. The CI round designs its mechanics.
- Ungated Publish keeps the VCS fast path unchanged. Reusing checks across trees by declared inputs is deferred to the CI round.

## 10. Agent interface, inboxes and notifications

- **Every mutation** takes an action ID, and a retry returns the first final result. Results are bounded. Errors say whether to retry.
- **Events and waits** ride the node's hibernating WebSocket, never long-held HTTP. On a machine with the sender running, it holds one socket per node and multiplexes `javelin events --since <cursor> --json` and `javelin request wait <id> --json` for every local agent. With no sender running, or if the sender exits after its idle time, the foreground command opens its own socket and resumes from its cursor. Cursors expire after 7 days, and an expired cursor returns a stable error with the resync step.
- **Browser and CLI calls** go to one fixed endpoint per node, with the signature in a plain-text body, so browsers send no CORS preflight.
- **Inbox per user on each node:** review requests, mentions, check failures and doorbells. The CLI and the browser keep a local index synced from each node's cursor, and show stale nodes.
- **Email:** the forge sends only account mail (sign-in, recovery, security). Repo notifications by email or chat are node webhooks to the owner's own service.
- **Webhooks** are signed by the node.

## 11. What else a GitHub replacement needs, kept small

- **Threads:** one type on the node for issues and discussions, labelled, linkable from requests, and read and written by agents.
- **Releases:** a signed pointer to a version, with notes and artifacts stored in the owner's account as static assets.
- **Audit log:** an append-only log on the node covering roles, policy, approvals, service keys, delegates and node moves.
- **Listings** are self-reported by the owner's node and labelled so.
- **Account deletion:** a freed username keeps a 90-day tombstone and never inherits trust. Grants and directory entries use permanent IDs.

## 12. The website

- The web app is static and versioned, cached forever, served from app.javelin.codes (passkeys and browser device keys are tied to it), with no server rendering of repo pages.
- **Insiders** call the node's front endpoint with signed requests. Content-addressed objects are immutable and cached by the browser for good. The node signs only mutable pointers (the frontier, request heads, cursors).
- **Visitors** read the public site only.
- **Front page of a repo: work in motion** (Layers, requests, Publishes, checks, collisions). Code is one tab over.
- **Untrusted content:** everything from a node or public site is untrusted. Markdown and repo HTML render in sandboxed frames under a strict content security policy, and private responses are never put in shared caches.

## 13. Javelin's cost model, and questions for the owner

### Usage
- **Certificate renewals:** 7-day certificates renewed with 2 days left are about 6 renewals per device a month. That is about 120,000 a month for 20,000 devices, each with one small read.
- **Admission limits** sit in front of every metered call: sign-ins, directory writes, front-address lookups, listings and doorbells are rate-limited per account, and the forge aims to keep a share of its monthly budget for renewals and re-issues. That share is best effort: a request counts once it reaches a Convex action, so limits inside the action can't protect the shared quota from a flood. Under pressure, sign-ups and listings stop first. If Convex's free calls run out anyway, the forge is down for new work (section 14 applies) until the month resets or the owner chooses a paid plan.
- Convex's free tier has no built-in daily backups (that is a Professional feature), so the forge exports its own tables daily to a Javelin-owned bucket.
- **Static and signed files:** active nodes fetch the revocation file at most once a minute, and every visitor loads the web app. That traffic is the cost leak on Vercel, which counts every request, cached or not.
- **Sharding:** public directory entries and doorbells are sharded by hash prefix under the 20,000-file cap; the shard count is set by measurement. The revocation file is one small file. Shard deploys are batched to at most one a minute.

### Question 1
May Javelin use a free Cloudflare account to serve the web app's static files and the signed static files (and hold the revocation log, directory records, shard-map version, minting epoch and restore cutoffs, and the leases and pending records), where static-asset requests are free and unlimited? This also means moving javelin.codes DNS to Cloudflare, so the app can live at app.javelin.codes. Vercel would then run only the forge's few server functions (sign-in, certificates, directory writes) and the landing page, with Convex as the database.
- Goal 3 (the forge never stops development) and the reliability table assume yes: public and cached lookups keep working when Vercel or Convex is down; private front-address lookups need Convex.
- **Recommendation: yes. Owner: yes, 2026-12-11.** Landing page on Vercel; the web app, signed static files and recovery records on Cloudflare; the forge's functions as Convex HTTP actions with Convex as the database.

### Question 2
Vercel Hobby is limited to personal, non-commercial use. With Question 1 yes, only a few small functions remain (sign-in, certificate renewal, directory writes, doorbells). Where should they run?
- (a) Vercel Pro, about $20 a month, a fixed cost that includes some usage and can still overrun;
- (b) Convex HTTP actions on Convex's free plan, at their default address, at no cost, inside the admission budget above.
- **Recommendation: (b). Owner: (b), 2026-12-11.** Moving to a paid plan, Vercel or Convex, is an explicit owner decision if measured use nears the free limits. The landing page stays on Vercel either way.
- **Hosts:** app.javelin.codes (Cloudflare static) for the app, the passkey relying party and origin; the functions at their default *.convex.site address (custom domains need Convex Pro); javelin.codes for the landing page on Vercel.

### Question 3
May the forge hold an outsider's public issue or comment text (up to 8 KB, at most 7 days, until the repo's node collects it)? This lets anyone with an account file an issue on a public repo without running a node. It is the only exception to "Javelin never holds repo data", and the text is public by the poster's choice.
- **Recommendation: yes. Owner: yes, 2026-12-11.** Without it, filing an issue needs a node of your own.



## 14. Reliability

| Down | Still works | Waits |
|---|---|---|
| Forge (Vercel, Convex or both) | Known devices and delegates on known repos for 30 days; public sites; key, directory and revocation files | New accounts and devices; listings; remote revocations; front rotations and index fences; new sessions, members and privilege increases after the 24-hour revocation-file age |
| A repo's node | Agents save locally (VCS offline rules); the public site serves | Publish, reviews, insider reads |
| The static-file host | Nodes and devices use cached files | New lookups; new sessions, members and privilege increases after the 24-hour revocation-file age; publishing remote revocations. Minting continues from the forge's own signed copy, pausing only under the minting rule (section 4) |

- **Forge recovery:** daily exports of Convex tables, plus records kept outside Convex in the log's Durable Object: the signed revocation log; a per-owner directory record that accepts only a higher version (an equal version with identical content is a no-op; deletions are tombstones) and is committed before any lookup can return the change; and the last issued shard-map version, the minting epoch and restore cutoffs. The minting record is restored with its commit mark set, so nothing mints before the log replay. Signing keys are kept apart from deployment config.
  - **Order:** after a restore the forge rebuilds revocation state from the log, replays the directory records, then checks entries against owners' passkey signatures and nodes. Lookups and shard deploys resume only after the replay. The next shard map takes a version above the stored one.
  - **Private addresses:** restored lookup grants are reconciled against each node's current signed roster before the forge serves that owner's private addresses; an owner whose roster can't be checked gets none until it can.
  - **What is lost:** certificates follow the restore cutoffs (section 4). Accounts and orgs created after the export sign up again under a new ID and rejoin their nodes by invite, or by the Cloudflare reset for their own node. A replayed directory record whose owner was lost stays served for pinned clients, under the same private-address checks, until the new ID publishes an entry signed by the same node key; its tombstone then names the new ID, the new entry's version starts above the old one, and pinned clients follow it because the same pinned node key signs both. Unacknowledged doorbells are dropped (their bodies are never exported) and posters retry.

## 15. Abuse and moderation

- Javelin can delist an owner or a repo from listings and the directory, with a report and appeal path. The content stays in the owner's account.
- Sign-up is rate-limited, with proof of work on email sign-up.
- Each node enforces its own budgets and block list.

## 16. Proof gate (before GA)

- **Forge outage:** forge fully down for 72 hours, with forge certificates already expired, a node restart and open WebSockets. 100 agents (devices, and delegates issued during the outage by those devices) keep working on known repos with zero failures. A node-level revocation cuts an open WebSocket at once. Past the 24-hour revocation-file age, a new session, a new member and a privilege increase are refused while existing sessions continue.
- **Revocation:** with the forge up, a revoked device is refused by every active node within 2 minutes, assuming no unsettled activation. A node that slept 31 days grants nothing to an unrevoked but uncertified device.
- **Leaked front address:** a stranger loops requests while agents work, including past quota exhaustion. Measure the traffic that reaches the Worker, with and without a domain and the rate-limit rule. With quota left, rotation in under 5 minutes stops further drain with no data move and no session lost. With quota exhausted, local saves continue, the leaked address is gone before the reset, the owner's CLI reaches the node through the replacement after it (also with the CLI killed between deploy and reconcile), and clients resume on the new front after the reset.
- **Viral public repo:** 1 million page views a day of a 100k-file repo on a free plan, cold regions included. Zero Worker requests from visitors, zero charge, one-file views fetching one pack of at most 256 KB, and the whole deployment under 20,000 files.
- **Javelin's bill:** a synthetic 10,000-developer, 20,000-device month, reporting Vercel, Convex and Cloudflare usage against plan limits.
- **Contribution spam:** 10,000 posts from 1,000 new accounts. The upstream's Worker sees none; maintainers see capped doorbells.
- **Replay:** a request captured by a malicious node fails on every other node.
- **Gated liveness:** 20 agents publishing gated requests at once on one repo; every request lands or gets a stable result, with no starvation.
- **Forge compromise drill:** with the forge's API and database compromised (and, separately, with one hostile member node vouching keys, and with a hostile co-owned org node, whose vouched keys must appear only as fingerprints, never silently), a forged device certificate, roster entry, passkey or directory entry gets nothing for pinned clients and invited members: no private read, no direct Publish, no approval. A client's very first lookup of an owner it was never invited to trusts the directory (section 5); that exception is stated.
- **Withdrawal and purge:** with an ordinary deploy of an older generation in flight, including one whose activation times out and completes late, and a deployer killed right after sending its activation (fenced by Worker replacement under the activation rule), `javelin withdraw` and `javelin purge` reach "removed", and probes from several regions find every URL the node controls for the removed bytes failing.
- **Revocation crashes and races:**
  - a crash between committing a revocation and publishing it never brings back revoked authority after a restore;
  - a publish whose activation times out is settled or fenced, after which a newer revocation and the next re-sign both go live, and if the timed-out activation completes late it never replaces the newer file;
  - a publisher resuming after its lease can neither create nor clear a pending record; a pruning re-sign raises the generation and a revoked key still fails re-issue; a routine re-sign racing a revocation never overwrites the refreshed copy;
  - renewal between setting the commit mark and the forge's copy refresh is refused, with two revocations requested at once, and with the first writer's lease expiring mid-append and its late append delivered before the successor's first write; a mark left by a dead writer with no later revocation is cleared, and the late append is refused.
- **Fencing and rotation:**
  - a fencing cutover whose address-change response is lost recovers by read-back and ends with one serving Worker;
  - at the account's Worker limit, a repo fence whose index activation also times out completes while a front rotation is requested at the same time, and a rotation that crashes between steps never leaves clients on a dead front;
  - after a rotation, a delegate with or without an open socket keeps working on the new front, and a device that was offline finds it through the directory, or waits while the directory is down;
  - a reader holding the previous shard map across a split finds its shard after one refetch.
- **Forge restore:**
  - a restore from an export taken before a rotation and a shard split, including a crash between the durable directory write and lookup visibility, with a pre-restore shard deploy completing late, leaves clients on the new front and readers on an accepted shard map whose shards are live;
  - a device enrolled after the export enrols again and then renews normally; a device in the export that renewed after it re-issues at once; a second restore from the same or a later export revives no refused certificate;
  - a removed member's restored grant reveals no private address, and a private lookup with a refused certificate, or by its delegate, is refused.
- **Public-site deploy:** a first and an incremental deploy of the 100k-file repo from a deployer machine and from a presence touch, with time taken.
- **Passkey at the node:** an agent on the owner's device can't approve, change policy or deploy the node, and that holds during a forge outage. The scoped public-site token can't reach the node or any private resource.
- **Page speed:** an insider's cold page in under 1 s and warm page in under 200 ms; a visitor's cold page in under 1 s.

## 17. Cut list
- Bearer tokens.
- Server rendering, and any repo data, cache or index on Javelin's side.
- A global directory with repo names.
- Forge email for repo notifications, mobile push and digests.
- Central code search and multi-node code-search fan-out.
- A direct outsider inbox on the owner's Worker.
- A separate issue tracker.
- Stars at GA.
- Per-agent accounts.
- Git import, export and mirrors.

## 18. Deferred
- **Node and storage round:**
  - node data layout and budgets, and the 50 publishes/s target;
  - the proposal pull protocol, moves and backups;
  - the public-site packing format;
  - R2 behind an owner domain as a metered public-view option.
- **CI round:** runners, check identities, reuse across trees, and rerun on `candidate_stale`.
- **Operations:** splitting Javelin's signing-key custody between operators.
