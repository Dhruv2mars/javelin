#!/usr/bin/env bash
# Runs one timing probe or benchmark with the host to itself, or refuses to report a timing.
# Timings taken while another agent's workload runs on the same machine are noise, so every
# probe and bench script that prints a timing runs through this:
#
#   tools/quiet-host.sh COMMAND [ARGS...]
#
# It refuses, exit 75 and "host busy: ..." on stderr, without running COMMAND when another
# timing run holds the host lock or the 1-minute load average is above the limit. COMMAND's
# stdout is held back until it ends and printed only when this run still holds the lock, so a
# refused or interrupted run never prints a timing. Its stderr and exit status pass through.
#
#   JAVELIN_QUIET_MAX_LOAD  load average limit (default: the number of CPUs)
#   JAVELIN_QUIET_WAIT      seconds to wait for the lock and a quiet host before refusing (0)
#   JAVELIN_QUIET_LOCK      the lock (default /tmp/javelin-timing.lock, one per host)
#
# The lock is a symlink whose target is the owner's PID, created atomically by ln -s. A lock
# whose owner is no longer running is removed. macOS has no flock(1).
set -uo pipefail

if (( $# == 0 )); then echo "usage: tools/quiet-host.sh COMMAND [ARGS...]" >&2; exit 64; fi
lock=${JAVELIN_QUIET_LOCK:-/tmp/javelin-timing.lock}
max_load=${JAVELIN_QUIET_MAX_LOAD:-$(getconf _NPROCESSORS_ONLN)}
deadline=$((SECONDS + ${JAVELIN_QUIET_WAIT:-0}))

load() { # the 1-minute load average
  if [[ -r /proc/loadavg ]]; then cut -d' ' -f1 /proc/loadavg
  else sysctl -n vm.loadavg | tr -d '{}' | awk '{print $1}'; fi
}

busy() { # REASON: wait, or refuse once the wait is over
  if (( SECONDS >= deadline )); then echo "host busy: $1; no timing reported" >&2; exit 75; fi
  sleep 1
}

owned() { [[ "$(readlink "$lock" 2>/dev/null)" == "$$" ]]; }

out=
release() { owned && rm -f "$lock"; [[ -n $out ]] && rm -f "$out"; }
trap release EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

while :; do
  if ln -s "$$" "$lock" 2>/dev/null; then
    now=$(load)
    if awk -v l="$now" -v m="$max_load" 'BEGIN { exit !(l <= m) }'; then break; fi
    rm -f "$lock"
    busy "load average $now is above $max_load"
    continue
  fi
  owner=$(readlink "$lock" 2>/dev/null) || continue
  if [[ $owner =~ ^[0-9]+$ ]] && ! kill -0 "$owner" 2>/dev/null && ! ps -p "$owner" >/dev/null 2>&1; then
    # A stale lock: remove it only if it still names the same dead owner.
    [[ "$(readlink "$lock" 2>/dev/null)" == "$owner" ]] && rm -f "$lock"
    continue
  fi
  busy "another timing run (PID $owner) holds $lock"
done

out=$(mktemp "${TMPDIR:-/tmp}/quiet-host.XXXXXX")
"$@" > "$out"
code=$?
if ! owned; then echo "host busy: lost $lock during the run; no timing reported" >&2; exit 75; fi
cat "$out"
exit "$code"
