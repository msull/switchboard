#!/bin/sh
# usage: run.sh <repo root> <empty work directory>
set -eu
here=$(cd "$(dirname "$0")" && pwd)
rsync -a --exclude target --exclude .git "$1/" "$2/tree/"
cat "$here/spike.rs" >> "$2/tree/tests/ui.rs"
cd "$2/tree"
CARGO_TARGET_DIR="$2/target" cargo test --locked --test ui spike_ -- --nocapture --test-threads=1
