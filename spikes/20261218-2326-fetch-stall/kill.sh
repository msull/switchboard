#!/bin/sh
# Usage: kill.sh TERM|KILL   Stops a fetch mid-download by signalling its process group.
SIG=$1; T=$(mktemp -d); trap 'kill $SP 2>/dev/null; rm -rf "$T"' EXIT
H=$(cd "$(dirname "$0")" && pwd)
git init -q "$T/up"; head -c 6000000 /dev/urandom > "$T/up/big"
git -C "$T/up" add big; git -C "$T/up" -c user.name=t -c user.email=t@t commit -qm one
git init -q "$T/c"
python3 -I "$H/slowhttp.py" "$T/up/.git" 1 > "$T/port" & SP=$!
while [ ! -s "$T/port" ]; do sleep 0.05; done; PORT=$(cat "$T/port")
URL="http://127.0.0.1:$PORT/x.git"
export GIT_TERMINAL_PROMPT=0
# start git as leader of its own group: perl setpgrp then exec
perl -e 'setpgrp(0,0); exec @ARGV' git -C "$T/c" fetch --quiet --prune "$URL" +refs/heads/*:refs/remotes/o/* &
sleep 3
GP=$(ps -A -o pid=,pgid=,command= | awk -v c="$T/c" '$0 ~ "fetch" && $0 ~ c && $0 !~ "awk" {print $2; exit}')
echo "group $GP members before signal (pid, pgid, command, with the temp dir elided):"
ps -A -o pid=,pgid=,command= | awk -v g="$GP" '$2==g' | sed "s|$T|\$T|g; s|127.0.0.1:$PORT|127.0.0.1:\$PORT|g"
echo "in-flight files before signal:"; (cd "$T/c/.git" && find . -name '*.lock' -o -name 'tmp_pack_*' | sort)
kill -$SIG -- -$GP; s=$(date +%s)
n=0; while [ -n "$(ps -A -o pgid= | awk -v g=$GP '$1==g')" ] && [ $n -lt 100 ]; do sleep 0.05; n=$((n+1)); done
echo "SIG$SIG: group gone after about $((n*50)) ms; members left: $(ps -A -o pgid= | awk -v g=$GP '$1==g' | wc -l | tr -d ' ')"
echo "left in clone after $SIG:"; (cd "$T/c/.git" && find . -name '*.lock' -o -name 'tmp_pack_*' | sort)
kill $SP; python3 -I "$H/slowhttp.py" "$T/up/.git" 0 > "$T/port2" & SP=$!
while [ ! -s "$T/port2" ]; do sleep 0.05; done; PORT=$(cat "$T/port2")
git -C "$T/c" fetch --quiet --prune "http://127.0.0.1:$PORT/x.git" +refs/heads/*:refs/remotes/o/*; echo "next fetch exit=$?"
git -C "$T/c" for-each-ref
