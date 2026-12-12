#!/bin/sh
# Part 3: run every non-ignored test of tests/gate.rs N times in a copy
# of the tree, keeping the output of each failing run.
#   sh gate-loop.sh <copy of the tree> <runs>
set -u
cd "$1" || exit 1
cargo test --locked --test gate --no-run 2>/dev/null || exit 1
fails=0
i=0
while [ "$i" -lt "$2" ]; do
    i=$((i + 1))
    if ! out=$(cargo test --locked --test gate 2>&1); then
        fails=$((fails + 1))
        printf '== run %s\n' "$i"
        printf '%s\n' "$out" | grep -E "^test .*FAILED|panicked|SPIKE|left:|right:|test result"
    fi
done
echo "failed runs: $fails of $2"
