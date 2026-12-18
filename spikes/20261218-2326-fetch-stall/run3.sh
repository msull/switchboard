#!/bin/sh
# https (TLS) against a listener that accepts and never answers: does lowSpeed end the handshake?
T=$(mktemp -d); trap 'kill $LP 2>/dev/null; rm -rf "$T"' EXIT
H=$(cd "$(dirname "$0")" && pwd)
python3 -I "$H/silent.py" > "$T/port" & LP=$!
while [ ! -s "$T/port" ]; do sleep 0.05; done; PORT=$(cat "$T/port")
git init -q "$T/c"; export GIT_TERMINAL_PROMPT=0
s=$(date +%s); git -C "$T/c" -c http.lowSpeedLimit=1000 -c http.lowSpeedTime=3 fetch --quiet "https://127.0.0.1:$PORT/x.git" 2>"$T/err" & p=$!
( sleep 20; kill -KILL $p 2>/dev/null ) & w=$!; wait $p; rc=$?; kill $w 2>/dev/null
echo "K. https, TLS handshake never answered, lowSpeed 1000/3: exit=$rc after $(( $(date +%s) - s ))s: $(head -c 160 "$T/err" | tr '\n' ' ')"
