#!/bin/sh
# Usage: run.sh <repo root> <empty work dir>. Copies the tracked tree, appends
# the measuring test, and runs it once per variant. Writes nothing in the repo.
set -eu
repo=$1; work=$2; here=$(cd "$(dirname "$0")" && pwd)
for v in A B C D E; do
  rm -rf "$work/tree"; mkdir -p "$work/tree"
  git -C "$repo" archive HEAD | tar -x -C "$work/tree"
  cat "$here/measure.rs" >> "$work/tree/tests/ui.rs"
  python3 -I "$here/variants.py" "$work/tree" "$v"
  # archived files carry the commit time, so cargo would keep the last variant's build
  find "$work/tree/src" -type f -exec touch {} +
  echo "== variant $v"
  (cd "$work/tree" && CARGO_TARGET_DIR="$work/target" cargo test --locked -q --test ui spike_footer -- --nocapture --test-threads=1 2>&1) | grep -E 'units=|^error|panicked|test result' || true
done
