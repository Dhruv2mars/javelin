#!/bin/sh
# The proof gate (docs/architecture/vcs.md section 13): runs the probes in this folder, reads
# their "name key=value ..." lines and checks each number against the table in
# tools/vcs-gate/src/table.rs. Prints a table (gate, measured, target, result), or JSON with
# --json.
#
#   tools/vcs-probes/gate.sh [FOLDER] [--probe NAME]... [--json] [--fail-not-measured]
#                            [--save DIR] [--from DIR] [--platform macos|linux]
#
# FOLDER is the volume to measure; it is passed to every probe that takes one. --save DIR keeps
# each probe's output and report.json; --from DIR judges a saved run without running probes.
# "Not measured" is counted and printed; --fail-not-measured makes it fail the run.
# Exit: 0 no gate missed, 1 a gate missed, 2 a probe failed to run.
set -eu
if [ $# -gt 0 ] && [ "${1#-}" = "$1" ]; then
    folder="$(cd "$1" && pwd)"
    shift
    set -- --dir "$folder" "$@"
fi
cd "$(dirname "$0")/../.."
export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-1.99.0}"
exec cargo run --quiet --locked --release -p javelin-vcs-gate --bin vcs-gate -- "$@"
