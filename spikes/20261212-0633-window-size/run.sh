#!/bin/zsh
# Usage: run.sh <target dir outside the tree>. Opens one window for a few seconds.
HERE=${0:A:h}
CARGO_TARGET_DIR=${1:?target dir} cargo build --manifest-path "$HERE/Cargo.toml" || exit 1
"$1/debug/window-size"
vtool -show-build "$1/debug/window-size" | grep -E 'minos|sdk'
