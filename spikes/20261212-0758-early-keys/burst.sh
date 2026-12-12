#!/bin/bash
# The same send, from many fresh servers at once, with the user's own
# startup files: how long until the marker, and is it ever missing at 60 s?
# Usage: burst.sh [parallel] [rounds]. Private sockets only.
set -u
par=${1:-18}; rounds=${2:-30}
tmp=$(mktemp -d); pre="switchboard-test-facts428-$$"
trap 'for i in $(seq 1 $par); do tmux -L "$pre-$i" kill-server 2>/dev/null; done; rm -rf "$tmp"' EXIT
mkdir "$tmp/own"
for f in .zshenv .zprofile; do echo "[ -f \$HOME/$f ] && . \$HOME/$f" > "$tmp/own/$f"; done
echo '[ -f $HOME/.zshrc ] && . $HOME/.zshrc; HISTFILE=/dev/null' > "$tmp/own/.zshrc"
hex() { printf '%s' "$1" | xxd -p | fold -w2 | tr '\n' ' '; }
one() { # index
  sock="$pre-$1"; tail=$(uuidgen | tr -d -)
  echo "new-session -d -s s -x 200 -y 50 -e ZDOTDIR=$tmp/own" | env SHELL=/bin/zsh tmux -L "$sock" -f /dev/null start-server \; source-file -
  tmux -L "$sock" send-keys -t s: -H $(hex "echo GATE_MAR\"\"KER_$tail"); sleep 0.3
  tmux -L "$sock" send-keys -t s: -H 0d
  perl -MTime::HiRes=time,sleep -e '
    my ($s,$w)=@ARGV; my $t=time;
    while (time-$t<60) { my $p=`tmux -L $s capture-pane -p -t s: -S -50 2>&1`;
      if (index($p,$w)>=0) { printf "%.3f\n", time-$t; exit }
      sleep 0.025 }
    print "never\n", `tmux -L $s capture-pane -p -t s:`' "$sock" "GATE_MARKER_$tail"
  tmux -L "$sock" kill-server 2>/dev/null
}
echo "parallel=$par rounds=$rounds"; uptime
for r in $(seq 1 $rounds); do for i in $(seq 1 $par); do one $i > "$tmp/r$r-$i" & done; wait; done
uptime
cat "$tmp"/r* | grep -E '^[0-9]' | sort -n > "$tmp/all"
n=$(wc -l < "$tmp/all")
echo "seen=$n never=$(cat "$tmp"/r* | grep -c '^never')"
for q in 50 90 99 100; do echo "p$q=$(sed -n "$(( (n*q+99)/100 ))p" "$tmp/all")s"; done
grep -h -A10 '^never' "$tmp"/r* | head -30
