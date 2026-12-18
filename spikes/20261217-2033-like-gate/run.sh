#!/bin/sh
# usage: run.sh <repo checkout> <empty work dir>
# Copies 170cda5e, the tree without the fix, into the work dir, adds two tests, runs them before and after the fix.
set -e
here=$(cd "$(dirname "$0")" && pwd)
git -C "$1" archive 170cda5e | tar -x -C "$2"
cat "$here/tests.rs" >> "$2/dispatch/tests/first_slice.rs"
cd "$2"
echo "== before"
cargo test --locked -p dispatch --test first_slice spike_like -- --nocapture --test-threads=1 || true
python3 -I "$here/fix.py" dispatch/src/scheduler.rs
echo "== after"
cargo test --locked -p dispatch --test first_slice spike_like -- --nocapture --test-threads=1
