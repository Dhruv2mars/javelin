#!/bin/sh
# Unclean-start recovery's numbers (docs/architecture/vcs.md section 13, "Crash and recovery":
# recovery time and disk reads after a power cut with 100 live Layers), over the real save log,
# machine, capture and sender against the mock node: the pass with nothing to do, the check
# every later command makes, after a restart with the node reachable and unreachable, with one
# torn log, and with a sent Publish resolved by its action ID. Prints "name key=value ..." lines.
#
#   tools/vcs-probes/recovery.sh [DIR] [--layers N] [--files N] [--rounds N]
#
# DIR picks the volume to measure on; without it a temporary folder is used and removed.
set -eu
cd "$(dirname "$0")/../.."
export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-1.99.0}"
cargo build --quiet --release --locked -p javelin-layer --example recovery_probe
target_dir="$(cargo metadata --format-version 1 --no-deps | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')"
case "${1:-}" in
  ""|--*) parent="${TMPDIR:-/tmp}" ;;
  *) parent="$1"; shift ;;
esac
work="$(mktemp -d "$parent/javelin-recovery-probe.XXXXXX")"
# Bases are read-only by design, so the cleanup makes them writable first.
trap 'chmod -R u+w "$work"; rm -rf "$work"' EXIT INT TERM
"$target_dir/release/examples/recovery_probe" "$work" "$@"
