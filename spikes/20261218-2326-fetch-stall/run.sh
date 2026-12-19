#!/bin/sh
# Usage: run.sh   (needs git, ssh, python3). Everything under a temp dir.
T=$(mktemp -d); trap 'kill $LP 2>/dev/null; rm -rf "$T"' EXIT
H=$(dirname "$0"); H=$(cd "$H" && pwd)
python3 -I "$H/silent.py" > "$T/port" & LP=$!
while [ ! -s "$T/port" ]; do sleep 0.05; done; PORT=$(cat "$T/port")
git init -q "$T/c"
secs() { # run "$@" under a 20s watchdog; print seconds and exit status
  s=$(date +%s); "$@" >/dev/null 2>"$T/err" & p=$!
  ( sleep 20; kill -KILL $p 2>/dev/null; echo watchdog >> "$T/wd" ) & w=$!
  wait $p; rc=$?; kill $w 2>/dev/null
  echo "  exit=$rc after $(( $(date +%s) - s ))s; stderr: $(head -c 200 "$T/err" | tr '\n' ' ')"
  [ -f "$T/wd" ] && echo "  (killed by 20s watchdog: still hanging)"; rm -f "$T/wd"
}
export GIT_TERMINAL_PROMPT=0
echo "A. https, accept and never answer, no limits (20s watchdog)"
secs git -C "$T/c" fetch --quiet --prune "http://127.0.0.1:$PORT/x.git"
echo "B. https, http.lowSpeedLimit=1000 http.lowSpeedTime=3"
secs git -C "$T/c" -c http.lowSpeedLimit=1000 -c http.lowSpeedTime=3 fetch --quiet --prune "http://127.0.0.1:$PORT/x.git"
echo "B2. same through env GIT_HTTP_LOW_SPEED_LIMIT/TIME"
GIT_HTTP_LOW_SPEED_LIMIT=1000 GIT_HTTP_LOW_SPEED_TIME=3 secs git -C "$T/c" fetch --quiet --prune "http://127.0.0.1:$PORT/x.git"
echo "C. ssh (real ssh), no options (20s watchdog)"
secs git -C "$T/c" fetch --quiet --prune "ssh://127.0.0.1:$PORT/x.git"
echo "D. ssh BatchMode + ServerAliveInterval=2 ServerAliveCountMax=2 (no ConnectTimeout)"
GIT_SSH_COMMAND="ssh -o BatchMode=yes -o ServerAliveInterval=2 -o ServerAliveCountMax=2" secs git -C "$T/c" fetch --quiet --prune "ssh://127.0.0.1:$PORT/x.git"
echo "E. ssh BatchMode + ConnectTimeout=3"
GIT_SSH_COMMAND="ssh -o BatchMode=yes -o ConnectTimeout=3" secs git -C "$T/c" fetch --quiet --prune "ssh://127.0.0.1:$PORT/x.git"
