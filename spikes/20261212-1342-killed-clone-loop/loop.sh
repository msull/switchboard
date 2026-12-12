#!/bin/sh
# Loops one test, 8 at a time, under busy shells this script starts and stops itself.
# The number of busy shells is adjusted every 5 s to hold the 1-minute load near TARGET.
# Keeps the log of every run that did not exit 0.
# usage: loop.sh <test binary> <runs> <out dir>
bin=$1 runs=$2 out=$3
TARGET=${TARGET:-30}
mkdir -p "$out/fail"
cat > "$out/one.sh" <<'ONE'
# An odd run has RACE_WAIT=0 and an even one 1; only a binary built with instrument.patch reads it.
RACE_WAIT=$((($3 + 1) % 2)) RUST_BACKTRACE=1 "$1" git::tests::a_killed_clone_is_started_again_by_a_new_runner_and_fails_its_own --exact --nocapture > "$2/$3.log" 2>&1
s=$?
if [ $s -eq 0 ] && grep -q '1 passed' "$2/$3.log"; then rm "$2/$3.log"; echo p >> "$2/passed"; else echo "exit $s" >> "$2/$3.log"; mv "$2/$3.log" "$2/fail/"; fi
exit 0
ONE
# The governor owns the busy shells, so it alone stops them.
cat > "$out/load.sh" <<'LOAD'
pids=""
n=0
trap 'kill $pids 2>/dev/null; exit 0' TERM INT
add() { sh -c 'while kill -0 "$0" 2>/dev/null; do i=0; while [ $i -lt 100000 ]; do i=$((i+1)); done; done' $$ & pids="$pids $!"; n=$((n+1)); }
drop() { set -- $pids; kill "$1" 2>/dev/null; shift; pids="$*"; n=$((n-1)); }
i=0; while [ $i -lt 14 ]; do add; i=$((i+1)); done
while :; do
  sleep 5 & wait $!
  l=$(sysctl -n vm.loadavg | awk '{print int($2)}')
  echo "$(date -u +%H:%M:%S) load1=$l busy=$n" >> "$1"
  if [ "$l" -lt $(($2 - 1)) ] && [ $n -lt 40 ]; then add; add; fi
  if [ "$l" -gt $(($2 + 3)) ] && [ $n -gt 0 ]; then drop; fi
done
LOAD
sh "$out/load.sh" "$out/load.txt" "$TARGET" & gov=$!
trap 'kill $gov 2>/dev/null; wait $gov' EXIT
i=0; while [ $i -lt 12 ]; do sleep 5; i=$((i+1)); done   # let the load build
: > "$out/passed"
echo "start $(date -u +%FT%TZ) $(uptime)"
seq 1 "$runs" | xargs -P 8 -n 1 sh -c 'sh "$0/one.sh" "$1" "$0" "$2"' "$out" "$bin"
echo "end $(date -u +%FT%TZ) $(uptime)"
echo "passed=$(wc -l < "$out/passed" | tr -d ' ') failed=$(ls "$out/fail" | wc -l | tr -d ' ') of $runs"
