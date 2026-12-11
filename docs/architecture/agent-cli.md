# `javelin core`: what section 11 leaves open

`javelin core` is the agent interface over the new engine (vcs.md section 11), one level down
until the old command line is removed. Section 11 fixes the principles (JSON on every command,
stable codes, every error names the next command, no prompts, the current folder is the Layer,
counts before lists). This page records only the fields and choices it leaves undefined. The
code is `crates/javelin-agent`; every command goes through its `contract` module.

## Envelope

With `--json`, stdout holds exactly one JSON object and a newline:

    {"ok": true,  "command": "layer create", "result": {...}}
    {"ok": false, "command": "layer create", "error": {"code", "message", "state", "next", "detail"}}

- `code`: the wire name of an `ErrorCode` (javelin-model). `not_built` is new: a command the
  spec names whose engine is another area's.
- `state` (undefined in section 11): the Layer the error was met in, `{"repo", "layer",
  "state"}` with `state` one of `live`, `hibernated`, `lazy`, `materializing`,
  `recovering`; `null` when no Layer was involved.
- `next`: always a command line to run next.
- `detail`: machine-readable facts behind the error, or `null`: `budget_exceeded` carries
  `{"needed", "available", "close"}`, `disk_full` `{"free", "reserve"}`, `offline`
  `{"remaining"}`, a refused `hooks install` the per-tool results.

Without `--json`, success is short text on stdout and a failure is
`javelin: <code>: <message>` plus `next: <command>` on stderr.

**Exit status** (undefined in section 11): 0 for `ok: true`, 1 for any error. Never 2: agent
tools read 2 from a hook as "block this tool call".

Outcomes that change nothing are data, not errors: `layer hibernate` answers
`{"hibernated": false, "outcome": "ineligible", "reasons": [...]}`, `narrow`
`{"narrowed": false, "blocked": [...]}`, and a hook fired outside any Layer
`{"layer": null, "skipped": "not_in_layer"}`.

Lists: `--limit N` (default 100), answered as `count` (all), `shown` and `more`.

## Where a command runs

Section 11 names only "the current folder is the Layer". The rest, smallest first:

| What | Flag | Environment | Otherwise |
|---|---|---|---|
| Machine root | `--root` | `JAVELIN_ROOT` | the root of the Layer the current folder is in |
| Repo | `--repo` | `JAVELIN_REPO` | the current Layer's, or the only repo on the root |
| Layer | `--layer` | `JAVELIN_LAYER` | the Layer the current folder (or a hook's payload) is in |
| Node | `--node mock:<folder>` | `JAVELIN_NODE` | none: `sync`, `sender` and a foreground `publish` answer `not_built`; other commands work offline and start no sender |

Hooks install writes under `HOME` only (`CLAUDE_CONFIG_DIR` and `CODEX_HOME` are honoured
for those two tools).

`layer hibernate --now <unix seconds>` sets the clock the 15-minute quiet window is measured
on, as the runtime's own `now` parameter does; it exists for tests and probes.

## Recovery before every command

Every command but `version`, `help`, `setup`, `status` and `doctor` runs the machine's
unclean-start recovery pass (`recover_machine`, section 10) before it touches the machine,
with the node when one is named (a tail the node holds beyond a local log is appended, frozen
Publishes are resolved by action ID) and with the local log as the truth otherwise (the Layer
is marked for its offline-suffix resend, which the next drain with the node sends). `status`
never waits and never recovers: an unclean Layer shows `shape: "recovering"` and
`recovery.unclean: true`. `doctor` doesn't recover either: it must see what recovery would
settle, as it does for leftover intents. A Layer the pass can't recover is left to its own
commands, which recover it on entry and report the error there.

Once the boot is recovered the pass is one small file read. Measured with
`examples/recovery_gate.rs` (release, 50 live Layers, 300 fresh processes, each its first call
including the boot ID read): p50 27.5 µs, p99 47.8 µs, max 88.5 µs.

## Publish

`publish` takes `--force-open`, `--dry-run`, `--queue`, `--dismiss`, `--wait <seconds>` (how
long the foreground Publish waits for its log and its answer; default 30), `--session <id>` (or
`JAVELIN_SESSION`: the caller's own open turn is not a sibling's), `--limit` and `--node`.
`--update` is `not_built` (Update is not built). Each outcome:

| Outcome | Answer |
|---|---|
| Published | `{"publish": "published", "action", "version", "changes", "layer", "readied"}` |
| Queued (node unreachable, or a sign-in or route to come back) | success: `{"publish": "queued", "action", "replaced", "changes", "offline": true, ...}` |
| `--queue` | success: `{"publish": "queued", "action", "replaced", "observed_base", "checkpoint", "changes", ...}`; no network |
| Sent, unresolved when the wait ends | error `publish_in_flight`, `detail: {"action", "sent": true}`, `next: javelin core status --layer <id>` |
| A second Publish while one is sent and unresolved | the same error, naming the outstanding action; no snapshot is taken |
| Conflict | success, as data: `{"publish": "conflict", "action", "conflicts": {"count", "shown", "more", "paths"}, "next"}`; the Layer is unchanged |
| Any Publish after a conflict | error `conflict`, `detail: {"paths"}`, `next: javelin core publish --dismiss --layer <id>` |
| Refused by the node | error with the node's code when it is a stable code, else `invalid_input`; `detail: {"action", "node_code", "detail"}`, `next` names `--dismiss` |
| Refused before sending | `sibling_turn_open` (`next` names `--force-open`), the hold's code with `detail.paths`, `pending_capture`, `invalid_input` for an empty change list |

- Without a node, a foreground Publish is `not_built` with `next: javelin core publish --queue
  --layer <id>`, checked before any snapshot is taken.
- `--dry-run` checkpoints (capture, never a Publish), lists the change list as `{"path", "op":
  "put" | "delete", "content", "mode"}` with `count`, `shown` and `more`, and names what would
  refuse a Publish now (`would_refuse: {"code", "message", "paths"}` or `null`) and the queued
  action it would replace (`replaces`). It queues and sends nothing.
- `--dismiss` drops a conflicted or refused Publish (`{"dismissed": bool}`); never a queued or
  sent one. With Update not built, a Layer whose Publish conflicted can't be brought past the
  newer version yet: dismissing lets it publish other work, and the same paths conflict again.
- A conflicted or refused Publish shows in `status` (the Layer's and the machine's) and in the
  session-start hook's context. Other responses in the Layer don't carry it yet.

## Closing a Layer

`layer close` is the clean close at session end (section 10's "clean close" mark): a complete
checkpoint, then the Layer's open mark goes, so a restart finds nothing to recover in it. It
answers `{"layer", "closed", "reason", "open_turns", "checkpointed", "next"}`; `closed: false`
with `reason` `open_turn` (another session's turn) or `pending_capture` is data. `--session`
(or `JAVELIN_SESSION`) ends that session's turn first. The Layer stays: section 4's close, which
removes a Layer through the trash with a recovery destination, is not built, and would need
another name.

The Stop hook ends its session's turn and closes the Layer when no other session has an open
turn left in it, so a Layer idle between turns is clean. `SubagentStop` only checkpoints: the
parent is still at work. The next Javelin invocation in the Layer marks it open again. Its
reply adds `closed`. Limit: hand edits or a tool's write made after a clean close and before
the next Javelin invocation in that Layer are not covered by recovery after a power cut (no turn
start hook marks the Layer open; nothing opens turns yet, see below).

Open turns: nothing records them yet (no hook knows its agent's process). Publish, close and
hibernation honour any turn record that exists.

## Recovery

`recovery` (section 10 calls the node's part "see javelin stash"; the recovery folder's
cleaner is `javelin recovered clear` in section 4; neither is built) shows the last
unclean-start recovery. For a Layer: `{"layer", "recovered", "unclean", "resend", "cut_at",
"appended_from_node", "restored", "kept", "not_local", "from_node"}`, where `restored` lists
`{"path", "case", "stashed"}` (`case`: `earlier_content`, `before_restart`, `mode`,
`missing`; `stashed` the disk copy kept beside the Layer), `kept` the paths kept as new
saves, `not_local` the paths left alone because their bytes aren't held here, and `from_node`
`{"paths", "folder", "records"}` what the node held that the local log won over. Without a Layer:
every Layer of the repo with something to report.

## Status

`status` adds an `unavailable` object: each field section 11 lists that the local core can't
answer yet, mapped to the reason (news and how far behind, watcher coverage, dependency trees,
ignored new paths, memory pressure).

The Layer's object adds `publish` (`{"outstanding", "last_published"}`: `outstanding` is
`null` or `{"state": "queued", "action", "checkpoint", "offline"}`, `{"state": "sent", ...}` or
`{"state": "parked", "action", "reason", "code", "detail", "conflicts"}`) and `recovery`
(`{"unclean", "resend", "restored", "recovered_from_node", "next"}`). The machine adds
`publishes` (every queued, sent and failed Publish on the machine: `count`, `queued`, `sent`,
`failed`, `shown`, `more`, `list`) and `recovery` (`items`, the recovery folder's copies;
`recovered_this_boot`; `layers`, those recovering or with a report).

## The sender

A command starts the sender (`ensure_running`, never waiting for it) when a node is known and
the send queue has items: `layer create`, `checkpoint`, `layer close`, `publish`, every hook,
and an interactive `sync` that returns with items left (offline, or queued meanwhile). A save, a
create and a queued Publish all leave an item, so this one check covers the start reasons those
commands meet (section 3). Not started: by `status` (it changes nothing), by the OS-job
`sync` (it is the drainer), without a node (nothing to send to), or for a non-empty trash or an
admitted clone, scan or build (the sender doesn't host those jobs yet). Hooks know the node from
`JAVELIN_NODE`. The sender runs as `javelin core sender --root <root> --node <node>`: it recovers
first, then drains until idle and exits; with the OS retry job installed, an unreachable node is
no reason to stay alive.

## Doctor

Each check is `{"id", "status", "summary", "detail", "fix"}`, with `status` one of `ok`,
`warn`, `fail`, `not_available` (not answerable yet, with the reason in `summary`) and
`not_applicable` (not on this platform). `counts` comes before `checks`. IDs are stable.

`recovery.layers` names the Layers that need recovery: `unclean` (open when the machine last
stopped; `fix: javelin core layer list`, or any command that recovers) and `resend` (recovered
offline, waiting to resend their log; `fix: javelin core sync`), with `recovered_this_boot`.

## Error codes no command reaches yet

| Code | Why |
|---|---|
| `deps_shared`, `deps_missing` | dependency trees (section 5) are not built |
| `update_incomplete` | Update and Stack are not built |
| `pending_capture` | the runtime finishes a pending checkpoint in the same call; no journal source is wired |
| `busy` | only a base build returns it, and no command builds a base |
| `layer_diverged` | reached as data: the sender parks the item and `status` shows `queue.parked` naming it |
