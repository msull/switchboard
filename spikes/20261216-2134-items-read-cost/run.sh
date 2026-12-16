#!/bin/sh
# Usage: run.sh <repo root> [real items .json]. Prints sizes and times only.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$1" && pwd)
work=$(mktemp -d)
cp -R "$here/src" "$work/src"
sed "s|@REPO@|$repo|g" "$here/Cargo.toml.in" > "$work/Cargo.toml"
cp "$repo/Cargo.lock" "$work/Cargo.lock"
cargo run --release --offline --quiet --manifest-path "$work/Cargo.toml" -- ${2:+"$2"}
swift "$here/extra_keys.swift"
