#!/bin/sh
# Usage: ./run.sh   (reads this Mac's Dispatch evidence; writes only to temp)
set -e
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
CARGO_TARGET_DIR="$tmp/target" cargo run --release --quiet -- \
  "$HOME/Library/Application Support/Dispatch/tickets" "$tmp"
