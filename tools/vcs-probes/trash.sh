#!/bin/sh
# Proof-gate numbers for the trash queue and hibernation (docs/architecture/vcs.md section 13).
# Prints `name key=value ...` lines. Needs about 1 GB free on the measured volume.
#
#   tools/vcs-probes/trash.sh              # 100k files per Layer, 10 Layers
#   JAVELIN_PROBE_DIR=/javelin tools/vcs-probes/trash.sh   # measure another volume
set -eu
cd "$(dirname "$0")/../.."
exec cargo run --quiet --locked --release -p javelin-machine --example trash_probe
