#!/bin/sh
# usage: run.sh <repo checkout>   (copies it to a scratch dir; the checkout is not touched)
set -e
SRC=${1:?repo checkout}
W=$(mktemp -d)
rsync -a --exclude target --exclude .git "$SRC"/ "$W"/
cat "$(dirname "$0")/repro.rs" >> "$W/tests/ui.rs"
cd "$W"
CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$W/target} cargo test --locked --test ui spike_671 -- --nocapture --test-threads=1 2>&1 | tail -30
