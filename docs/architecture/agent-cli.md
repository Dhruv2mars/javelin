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
| Node (`sync` only) | `--node mock:<folder>` | `JAVELIN_NODE` | `not_built`: no node client exists yet |

Hooks install writes under `HOME` only (`CLAUDE_CONFIG_DIR` and `CODEX_HOME` are honoured
for those two tools).

`layer hibernate --now <unix seconds>` sets the clock the 15-minute quiet window is measured
on, as the runtime's own `now` parameter does; it exists for tests and probes.

## Status

`status` adds an `unavailable` object: each field section 11 lists that the local core can't
answer yet, mapped to the reason (news and how far behind, conflicts, watcher coverage,
dependency trees, ignored new paths, memory pressure).

## Doctor

Each check is `{"id", "status", "summary", "detail", "fix"}`, with `status` one of `ok`,
`warn`, `fail`, `not_available` (not answerable yet, with the reason in `summary`) and
`not_applicable` (not on this platform). `counts` comes before `checks`. IDs are stable.

## Error codes no command reaches yet

| Code | Why |
|---|---|
| `deps_shared`, `deps_missing` | dependency trees (section 5) are not built |
| `sibling_turn_open`, `publish_in_flight`, `conflict` | Publish is area 6's |
| `update_incomplete` | Update and Stack are not built |
| `pending_capture` | the runtime finishes a pending checkpoint in the same call; no journal source is wired |
| `busy` | only a base build returns it, and no command builds a base |
| `layer_diverged` | reached as data: the sender parks the item and `status` shows `queue.parked` naming it |
