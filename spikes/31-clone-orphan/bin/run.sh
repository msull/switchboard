#!/bin/sh
# usage: run.sh <empty work dir>
set -u
here=$(cd "$(dirname "$0")" && pwd)
W=$1; mkdir -p "$W"; cd "$W" || exit 1
S=switchboard-test-spike31-$$
trap 'tmux -L $S kill-server 2>/dev/null' EXIT
cp "$here/slow-upload-pack.sh" slow.sh; chmod +x slow.sh
rustc -o parent "$here/parent.rs"
git init -q -b main src && dd if=/dev/urandom of=src/blob bs=1048576 count=12 2>/dev/null
git -C src add blob && git -C src -c user.name=s -c user.email=s@invalid commit -qm blob
URL="file://$W/src"
tmux -L $S -f /dev/null new-session -d -s keep 'sleep 600'

procs() { ps -axo pid,ppid,pgid,stat,command | grep -F "$W" | grep -v -e grep -e run.sh -e 'tmux ' ; }
state() { # dir
  if [ -e "$1" ]; then echo "$1 exists: $(ls -A "$1" | tr '\n' ' ')"; else echo "$1 gone"; fi
  [ -e "$1/.git" ] && echo ".git: $(ls -A "$1/.git" | tr '\n' ' '); packs: $(ls "$1/.git/objects/pack" 2>/dev/null | tr '\n' ' ')"
}
start() { # mode dir
  tmux -L $S new-session -d -s r "$W/parent $1 git clone --quiet -u $W/slow.sh $URL $W/$2"
  sleep 3
}
reap() { for p in $(procs | awk '{print $1}'); do kill -9 $p 2>/dev/null; done; tmux -L $S kill-session -t r 2>/dev/null; sleep 1; }

for mode in same group; do
  echo "== A/$mode: tmux kill-session mid-clone"
  start $mode k-$mode; echo "-- before"; procs; state k-$mode
  tmux -L $S kill-session -t r; sleep 2; echo "-- 2 s after"; procs; state k-$mode
  if [ $mode = group ]; then
    echo "== B: fetch into the orphan's unfinished clone (a second runner's ensure_clone sees .git)"
    git -C k-group fetch origin --prune 2>&1; echo "fetch exit $?"
    git -C k-group config --get remote.origin.url || echo "no remote.origin.url"
    sleep 15; echo "-- orphan 15 s later"; procs; state k-group; git -C k-group log --oneline -1 2>&1
  fi
  reap
done

echo "== C: SIGKILL to the parent alone"
start same c; kill -9 "$(tmux -L $S list-panes -t r -F '#{pane_pid}')"; sleep 2; procs; state c; reap

echo "== C2: SIGTERM to the parent alone when a shell, not the parent, leads the pane (as under a terminal)"
tmux -L $S new-session -d -s r "sh -c '$W/parent same git clone --quiet -u $W/slow.sh $URL $W/c2; sleep 60'"
sleep 3; echo "-- before"; procs; pp=$(procs | awk '$5 ~ /parent$/ {print $1; exit}'); kill -TERM $pp; sleep 2; echo "-- 2 s after"; procs; state c2; reap

for sig in TERM HUP KILL; do
  echo "== D: SIG$sig to the clone's whole group"
  start group d-$sig
  pg=$(procs | awk '/git clone --quiet/ && !/parent/ {print $3; exit}')
  kill -$sig -- -$pg; sleep 2; procs; state d-$sig
  if [ $sig = KILL ]; then
    echo "-- clone again into the leftover"; git clone --quiet "$URL" d-KILL 2>&1; echo "exit $?"
    echo "-- fetch into the leftover"; git -C d-KILL fetch origin --prune 2>&1; echo "exit $?"
    echo "remote url: $(git -C d-KILL config --get remote.origin.url)"
    echo "origin/HEAD: $(git -C d-KILL symbolic-ref refs/remotes/origin/HEAD 2>&1)"
    echo "HEAD commit: $(git -C d-KILL rev-parse --verify -q HEAD || echo none)"
    echo "work tree: $(ls d-KILL | tr '\n' ' ')(empty means never checked out)"
    state d-KILL
  fi
  reap
done

echo "== E: an OpenSSH passphrase prompt, stdin /dev/null, in a pane"
ssh-keygen -q -t ed25519 -N throwaway-pass -f key
for mode in same group; do
  tmux -L $S new-session -d -s r "env -u DISPLAY -u SSH_ASKPASS $W/parent $mode sh -c 'exec ssh-keygen -y -f $W/key </dev/null'"
  sleep 3; echo "-- $mode"; procs | grep ssh-keygen; tmux -L $S capture-pane -p -t r | grep -v '^$'
  reap
done
