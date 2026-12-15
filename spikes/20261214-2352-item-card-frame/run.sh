#!/bin/sh
# Builds and runs the spike; `CARGO_TARGET_DIR` keeps the build out of this folder.
set -eu
cd "$(dirname "$0")"
CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${TMPDIR:-/tmp}/item-card-frame-target}" cargo run --offline
