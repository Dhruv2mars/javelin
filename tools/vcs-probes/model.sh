#!/bin/sh
# Proof-gate numbers for javelin-model (docs/architecture/vcs.md section 13).
# Prints one `name key=value ...` line per measurement. Release build: the numbers are what
# the shipped binary does.
set -eu
cd "$(dirname "$0")/../.."
cargo run --quiet --locked --release -p javelin-model --example model_probe
