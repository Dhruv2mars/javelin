#!/usr/bin/env bash
# Capture probes (vcs.md section 7), in release mode. Prints one `name key=value ...` line per
# result. Extra arguments go to the probe, e.g. --files 20000 --cold-files 0.
set -euo pipefail
cd "$(dirname "$0")/../.."
exec cargo run --locked --release -q -p javelin-capture --example capture_probe -- "$@"
