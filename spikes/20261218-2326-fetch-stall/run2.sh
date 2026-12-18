#!/bin/sh
# ssh server that sent its banner and then stalls; and a stale lock left by a killed git.
T=$(mktemp -d); trap 'kill $LP 2>/dev/null; rm -rf "$T"' EXIT
H=$(cd "$(dirname "$0")" && pwd)
python3 -I "$H/banner.py" > "$T/port" & LP=$!
while [ ! -s "$T/port" ]; do sleep 0.05; done; PORT=$(cat "$T/port")
git init -q "$T/c"
t() { s=$(date +%s); "$@" >/dev/null 2>"$T/err" & p=$!; ( sleep 25; kill -KILL $p 2>/dev/null ) & w=$!
  wait $p; rc=$?; kill $w 2>/dev/null; echo "  exit=$rc after $(( $(date +%s) - s ))s: $(head -c 160 "$T/err" | tr '\n' ' ')"; }
export GIT_TERMINAL_PROMPT=0
echo "F. banner sent, then silence; ServerAliveInterval=2 CountMax=2, no ConnectTimeout (25s watchdog)"
GIT_SSH_COMMAND="ssh -o BatchMode=yes -o ServerAliveInterval=2 -o ServerAliveCountMax=2" t git -C "$T/c" fetch --quiet --prune "ssh://127.0.0.1:$PORT/x.git"
echo "G. same with ConnectTimeout=3"
GIT_SSH_COMMAND="ssh -o BatchMode=yes -o ConnectTimeout=3" t git -C "$T/c" fetch --quiet --prune "ssh://127.0.0.1:$PORT/x.git"
echo "H. a stale ref lock (what a SIGKILL during ref update leaves) fails the next fetch"
git init -q "$T/u"; echo a > "$T/u/f"; git -C "$T/u" add f; git -C "$T/u" -c user.name=t -c user.email=t@t commit -qm one
mkdir -p "$T/c/.git/refs/remotes/o"; : > "$T/c/.git/refs/remotes/o/main.lock"
git -C "$T/c" fetch --quiet "$T/u" '+refs/heads/*:refs/remotes/o/*'; echo "  exit=$?"
echo "I. banner then silence; ConnectTimeout=3 plus ServerAliveInterval=2 CountMax=2"
GIT_SSH_COMMAND="ssh -o BatchMode=yes -o ConnectTimeout=3 -o ServerAliveInterval=2 -o ServerAliveCountMax=2" t git -C "$T/c" fetch --quiet --prune "ssh://127.0.0.1:$PORT/x.git"
echo "J. fake ssh that sleeps (a command through core.sshCommand): only a wall-clock cap ends it; no ssh option is read"
printf '#!/bin/sh\nsleep 600\n' > "$T/fakessh"; chmod +x "$T/fakessh"
git -C "$T/c" config core.sshCommand "$T/fakessh"
GIT_SSH_COMMAND="$T/fakessh -o BatchMode=yes -o ConnectTimeout=3 -o ServerAliveInterval=2" t git -C "$T/c" fetch --quiet --prune "ssh://127.0.0.1:$PORT/x.git"
