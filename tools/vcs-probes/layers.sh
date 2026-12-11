#!/usr/bin/env bash
# Layers on the machine (docs/architecture/vcs.md section 13, "Javelin's own numbers" and
# "Layers and the machine"): create return time, time until ready, 100 creates at once with
# the load probe meanwhile, spare-clone claims, the shared base index and the idle probe.
#
#   tools/vcs-probes/layers.sh [DIR] [--files 100000] [--creates 100] [--ready 20] [--burst N]
#
# DIR is a folder on the volume to measure (default: the temp folder). Everything the probe
# makes lives in a scratch folder there and is removed at the end.
set -euo pipefail
cd "$(dirname "$0")/../.."
dir="${1:-${TMPDIR:-/tmp}}"
shift || true
cargo build --quiet --locked --release -p javelin-machine --example layers_probe
exec target/release/examples/layers_probe "$dir" "$@"
