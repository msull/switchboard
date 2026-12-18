#!/bin/sh
# From the repo root. Appends experiment.rs to tests/remote.rs for the
# run and prints the SPIKE lines. The file is put back from a copy made
# here, on any exit, and the run refuses to start over uncommitted work.
set -eu
target=tests/remote.rs
if ! git diff --quiet HEAD -- "$target"; then
    echo "$target has uncommitted changes; commit them first" >&2
    exit 1
fi
orig=$(mktemp)
cp "$target" "$orig"
trap 'cp "$orig" "$target" && rm -f "$orig"' EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
cat "$(dirname "$0")/experiment.rs" >> "$target"
cargo test --locked --test remote spike_repeat_decide -- --ignored --nocapture 2>&1 | grep -A1 "SPIKE"
