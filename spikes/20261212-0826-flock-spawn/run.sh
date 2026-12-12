#!/bin/sh
# Part 1: the lock alone. Writes the binary to a temp dir.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
out=$(mktemp -d)
rustc --edition 2024 -O "$here/flock_spawn.rs" -o "$out/flock_spawn"
"$out/flock_spawn"

# Part 2: the real startup path. Needs a copy of the tree with
# instrument.diff applied (and unlock.diff for the fixed side):
#   cat restart_under_spawn.rs >> <copy>/tests/gate.rs
#   cargo test --locked --test gate -- --ignored spike_restart_under_spawn --nocapture
