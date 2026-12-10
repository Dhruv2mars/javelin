#!/bin/sh
# Proof-gate probe for the change journals (docs/architecture/vcs.md sections 7 and 13).
# Prints "name key=value ..." lines.
#
# macOS: FSEvents write-then-read latency, 10,000 write-then-checkpoint pairs with misses,
# history replay of 100k files, and the mapped-write pass over every process.
# Linux: run as root, with JAVELIN_WATCH_TEST_DIR on the Javelin XFS volume:
#   sudo -E env "PATH=$PATH" JAVELIN_WATCH_TEST_DIR=/mnt/jv tools/vcs-probes/journal.sh
# for watcher events per second, reader CPU and memory, overflows, sentinel waits, and the
# mapped-write pass. Sizes: LATENCY_PAIRS, CHECKPOINT_PAIRS, CHECKPOINT_LAYERS, REPLAY_FILES,
# WATCH_FILES, SENTINEL_PAIRS.
set -eu
cd "$(dirname "$0")/../.."
export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-1.99.0}"
cargo build --locked --release -q -p javelin-capture --example journal_probe
echo "host os=$(uname -s) kernel=$(uname -r) cpus=$(getconf _NPROCESSORS_ONLN)"
exec ./target/release/examples/journal_probe
