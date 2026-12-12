#!/bin/bash
# Usage: run.sh <dir holding the patched `switchboard` and `switchboard-hook`> <out dir, short path>
# Build: copy the tree at the base commit, `git apply spike.patch`, then
# `cargo build --locked --bin switchboard --bin switchboard-hook`.
bin=$1; out=$2; mkdir -p "$out"
locked() { ioreg -n Root -d1 | grep -o '"IOConsoleLocked" = [A-Za-z]*'; }
one() { # name from state delay_ms [nosize]
    local d="$out/$1"; rm -rf "$d"; mkdir -p "$d/data" "$d/dispatch"
    printf 'window-size 900 600\nscreenshot %s\n' "$out/$1.png" > "$d/script"
    [ "$5" = nosize ] && sed -i '' '/window-size/d' "$d/script"
    echo "== $1 from=$2 state=$3 delay=$4 | before: $(locked)"
    env SWITCHBOARD_DATA_DIR="$d/data" SWITCHBOARD_TMUX_SOCKET=switchboard-test-shot \
        SWITCHBOARD_CONTROLLER=/dev/cu.none SWITCHBOARD_REMOTE_PORT=0 DISPATCH_DATA_DIR="$d/dispatch" \
        SWITCHBOARD_SCRIPT="$d/script" SPIKE_FROM="$2" SPIKE_STATE="$3" SPIKE_DELAY_MS="$4" \
        "$bin/switchboard" > "$d/log" 2>&1 &
    local pid=$!
    for _ in $(seq 40); do grep -qE 'SPIKE (CAPTURED|TIMEOUT)' "$d/log" && break; sleep 0.5; done
    kill "$pid"; wait "$pid" 2>/dev/null
    tmux -L switchboard-test-shot kill-server 2>/dev/null
    grep -E 'SPIKE|wgpu|captur' "$d/log"
    [ -f "$out/$1.png" ] && ls -l "$out/$1.png" | awk '{print "file bytes " $5}' || echo "no file"
    echo "after: $(locked)"
    rm -rf "$d/data" "$d/dispatch"
}
one logic-now logic normal 0
one ui-now ui normal 0
one logic-3s logic normal 3000
one ui-3s ui normal 3000
one minimized-logic logic minimized 2000
one invisible-logic logic invisible 2000
one minimized-ui ui minimized 2000
one nosize-now ui normal 0 nosize
one nosize-3s ui normal 3000 nosize
