#!/bin/sh
# The Layer runtime's proof-gate numbers (docs/architecture/vcs.md section 13), over the real save
# log, machine, capture and sender against the mock node: hook and status latency at 100k files,
# save-to-node and checkpoint latency, and hibernate and reopen of a full 100k-file Layer. Prints
# "name key=value ..." lines.
#
#   tools/vcs-probes/runtime.sh [DIR] [--files N] [--rounds N] [--saves N] [--sleeps N]
#
# DIR picks the volume to measure on; without it a temporary folder is used and removed.
set -eu
cd "$(dirname "$0")/../.."
export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-1.99.0}"
cargo build --quiet --release --locked -p javelin-layer --example runtime_probe
target_dir="$(cargo metadata --format-version 1 --no-deps | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')"
case "${1:-}" in
  ""|--*) parent="${TMPDIR:-/tmp}" ;;
  *) parent="$1"; shift ;;
esac
work="$(mktemp -d "$parent/javelin-runtime-probe.XXXXXX")"
# Bases are read-only by design, so the cleanup makes them writable first.
trap 'chmod -R u+w "$work"; rm -rf "$work"' EXIT INT TERM
"$target_dir/release/examples/runtime_probe" "$work" "$@"
