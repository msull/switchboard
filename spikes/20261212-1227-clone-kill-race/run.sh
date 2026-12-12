#!/bin/sh
# Builds the reproduction in a temp dir and runs it under CPU load it starts and stops itself.
# usage: ./run.sh [iterations per worker] [workers] [burners]
here=$(cd "$(dirname "$0")" && pwd)
out=$(mktemp -d)
rustc -O --edition 2024 -o "$out/race" "$here/main.rs" || exit 1
burners=""
n=0
while [ $n -lt "${3:-24}" ]; do
    sh -c 'while :; do :; done' &
    burners="$burners $!"
    n=$((n + 1))
done
trap 'kill $burners' EXIT
uptime
for mode in ${MODES:-now wait running running-wait}; do
    for delay in 0 40; do
        echo "== mode=$mode stop_delay<=${delay}ms"
        TMPDIR="$out" "$out/race" "${1:-100}" "${2:-8}" $mode $delay | tail -n 25 
    done
done
uptime
rm -rf "$out"
