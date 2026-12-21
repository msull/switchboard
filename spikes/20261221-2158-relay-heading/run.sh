#!/bin/sh
# ./run.sh <scenario> <rounds...>: the four conditions of a round run at once.
cd "$(dirname "$0")" || exit 1
s=$1; shift
for n in "$@"; do
  for c in ${CONDS:-typed pasted-bare today relayed}; do
    python3 -I run.py "$s" "$c" "$n" > "out-$s-$c-$n.json" 2> "out-$s-$c-$n.err" &
  done
  wait
done
