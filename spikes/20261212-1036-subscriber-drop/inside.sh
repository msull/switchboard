#!/bin/sh
# Runs inside the container started by run-linux.sh.
set -eu
apt-get update -qq
DEBIAN_FRONTEND=noninteractive apt-get install -y -qq python3 cmake g++ libclang-dev pkg-config libxkbcommon-dev libasound2-dev tmux procps >/dev/null
python3 -I /probe.py /src445
cd /src445
cargo test --locked --test remote --no-run >/tmp/build.log 2>&1 || { tail -40 /tmp/build.log; exit 1; }
B=$(ls target/debug/deps/remote-* | grep -v '\.d$')
one() { "$@" "$B" an_overflowed --nocapture 2>&1 | grep -E 'PROBE|panicked' || true; }
summary() { grep -oE 'rounds=[0-9]+|count_after_loop=[0-9]+|slow_resync=[a-z]+|fast_resync=[a-z]+|slow_end="[^"]*"' "$1" | sort | uniq -c; grep -E 'event-arm|read-arm|resync id=[0-9]+ Err' "$1" | sort | uniq -c || true; }
echo "== $(uname -r), $(nproc) CPUs"
echo "== alone x50"; for i in $(seq 50); do one env; done >/tmp/alone.txt; summary /tmp/alone.txt; grep -m3 -E 'result|last_revision' /tmp/alone.txt
echo "== all CPUs loaded 4x, x50"
pids=""; for i in $(seq $(($(nproc) * 4))); do yes >/dev/null & pids="$pids $!"; done
for i in $(seq 50); do one env; done >/tmp/load.txt; summary /tmp/load.txt
echo "== loaded and pinned to one CPU, x50"
for i in $(seq 50); do one taskset -c 0; done >/tmp/pin.txt; summary /tmp/pin.txt
kill $pids
echo "== whole remote binary x10"; for i in $(seq 10); do "$B" --nocapture 2>&1 | grep -E 'PROBE result|test result' || true; done >/tmp/all.txt; summary /tmp/all.txt
echo "== fast writer delayed 5 ms per event"; for i in 1 2 3; do one env PROBE_FAST_DELAY_MS=5; done
