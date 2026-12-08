#!/bin/sh
# Builds into a temporary target directory so nothing lands beside the source.
cd "$(dirname "$0")" || exit 1
CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${TMPDIR:-/tmp}/detail-frame-cost-target}" cargo run --release
