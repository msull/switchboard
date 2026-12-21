#!/bin/sh
# Usage: run.sh <repo checkout> <empty work dir>. Copies the tree at HEAD,
# appends probe.rs to the scheduler's test file there and runs the probes.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
repo=$1
work=$2
git -C "$repo" archive HEAD | tar -x -C "$work"
cat "$here/probe.rs" >> "$work/dispatch/tests/first_slice.rs"
cd "$work"
cargo test --locked -p dispatch --test first_slice probe_ -- --nocapture --test-threads=1
# The control: an answer at a counted stage with nothing open does wait.
cargo test --locked -p dispatch --test first_slice an_answer_waiting_for_a_slot_is_withdrawn_by_an_unslotted_park
