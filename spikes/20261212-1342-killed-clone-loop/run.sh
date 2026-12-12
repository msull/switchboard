#!/bin/sh
# Builds the test from this worktree and from a copy with instrument.patch, outside the tree, and loops both.
# usage, from the repository root: sh <this dir>/run.sh <work dir>
set -e
spike=$(cd "$(dirname "$0")" && pwd)
work=$(mkdir -p "$1" && cd "$1" && pwd)
build() { (cd "$1" && CARGO_TARGET_DIR="$2" cargo test --locked -p dispatch --lib --no-run 2>&1 | sed -n 's/.*Executable unittests src\/lib.rs (\(.*\))/\1/p'); }
plain=$(build "$PWD" "$work/target")
mkdir "$work/copy"
git archive HEAD | tar -x -C "$work/copy"
(cd "$work/copy" && patch -p1 < "$spike/instrument.patch")
patched=$(build "$work/copy" "$work/target2")
TARGET=30 sh "$spike/loop.sh" "$plain" 4800 "$work/run1"
TARGET=30 sh "$spike/loop.sh" "$patched" 9600 "$work/run2"
TARGET=48 sh "$spike/loop.sh" "$patched" 16000 "$work/run3"
