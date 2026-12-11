#!/bin/sh
# The local save log's proof-gate numbers (docs/architecture/vcs.md section 13), in release
# mode. Prints one "name key=value ..." line per measurement.
#
#   tools/vcs-probes/log.sh [folder]
#
# The optional folder is where the logs are written (default: a temporary folder); point it at
# the volume the Layers live on to measure that volume.
set -eu
cd "$(dirname "$0")/../.."
cargo run --quiet --locked --release -p javelin-log --example log_probe -- "$@"
