#!/bin/sh
# The sender's proof-gate numbers (docs/architecture/vcs.md section 13), against the mock node:
# start time, save-to-acknowledged latency, and the sender's CPU and memory with 100 Layers
# saving once a second for 60 s. Prints "name key=value ..." lines.
#
#   tools/vcs-probes/sender.sh [--layers N] [--seconds N] [--launchd] [--systemd]
#
# --launchd (macOS) and --systemd (Linux) also install the OS retry job under a probe name and a
# temporary queue folder, drop an item, report whether the OS ran the command, and remove it all.
set -eu
cd "$(dirname "$0")/../.."
export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-1.99.0}"
cargo build --quiet --release --locked -p javelin-sender --bin sender-harness --example sender_probe
target_dir="$(cargo metadata --format-version 1 --no-deps | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')"
exec "$target_dir/release/examples/sender_probe" --harness "$target_dir/release/sender-harness" "$@"
