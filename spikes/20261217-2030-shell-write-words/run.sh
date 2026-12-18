#!/bin/sh
# Usage: run.sh <repo root>. Compiles the tree's `shell_write_target` alone and prints what it returns.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
{
  echo 'use std::path::PathBuf;'
  sed -n '/^fn shell_write_target(/,/^}/p;/^fn unquote(/,/^}/p' "$1/src/adapters/transcript.rs"
  cat "$here/cases.rs"
} > "$tmp/main.rs"
rustc --edition 2024 -o "$tmp/probe" "$tmp/main.rs"
"$tmp/probe"
