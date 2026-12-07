#!/bin/sh
# usage: run.sh [repo] [work dir]
# Copies the crate to a work directory so nothing is built in the tree.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "${1:-$here/../..}" && pwd)
work=${2:-$(mktemp -d)}
mkdir -p "$work/src"
cp "$here/src/main.rs" "$work/src/"
sed "s|\.\./\.\.|$repo|" "$here/Cargo.toml" > "$work/Cargo.toml"
cp "$repo/Cargo.lock" "$work/Cargo.lock"
cargo run --release --manifest-path "$work/Cargo.toml" 2>"$work/build.log" || { tail -40 "$work/build.log"; exit 1; }
