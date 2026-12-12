#!/bin/sh
# Loops the real test, 8 at a time, under 24 busy shells this script starts and stops itself.
# usage: loop.sh <test binary> <runs>   (RACE_WAIT=1 makes a binary built with instrument.patch wait for the group)
bin=$1
out=$(mktemp -d)
cat > "$out/one.sh" <<'ONE'
"$1" git::tests::a_clone_stopped_on_a_prompt_is_killed_and_fails --exact --nocapture > "$2/$3.log" 2>&1 && rm "$2/$3.log"
exit 0
ONE
burners=""
for n in $(seq 1 24); do sh -c 'while :; do :; done' & burners="$burners $!"; done
trap 'kill $burners' EXIT
uptime
seq 1 "$2" | xargs -P 8 -n 1 sh "$out/one.sh" "$bin" "$out"
uptime
echo "test_failed=$(cat "$out"/*.log 2>/dev/null | grep -c panicked)"
cat "$out"/*.log 2>/dev/null | grep '^RACE left' | sort | uniq -c
echo "logs in $out"
