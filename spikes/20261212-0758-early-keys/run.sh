#!/bin/bash
# Keys sent to a tmux pane before zsh shows its first prompt: lost or late?
# Private socket only; the server is killed on exit.
set -u
tmp=$(mktemp -d); sock="switchboard-test-facts428-$$"
trap 'tmux -L "$sock" kill-server 2>/dev/null; rm -rf "$tmp"' EXIT
echo 'set -g remain-on-exit on' > "$tmp/tmux.conf"
mkdir "$tmp/slow" "$tmp/own"
echo 'sleep 8; HISTFILE=/dev/null' > "$tmp/slow/.zshrc"
# The user's own startup files, with history switched off.
for f in .zshenv .zprofile; do echo "[ -f \$HOME/$f ] && . \$HOME/$f" > "$tmp/own/$f"; done
echo '[ -f $HOME/.zshrc ] && . $HOME/.zshrc; HISTFILE=/dev/null' > "$tmp/own/.zshrc"
t() { tmux -L "$sock" -f "$tmp/tmux.conf" "$@"; }
now() { perl -MTime::HiRes=time -e 'printf "%.3f", time'; }
hex() { printf '%s' "$1" | xxd -p | fold -w2 | tr '\n' ' '; }
one() { # name zdotdir verbose
  tail=$(uuidgen | tr -d - ); want="GATE_MARKER_$tail"
  t0=$(now)
  echo "new-session -d -s $1 -x 200 -y 50 -e ZDOTDIR=$2" | env SHELL=/bin/zsh tmux -L "$sock" -f "$tmp/tmux.conf" start-server \; source-file -
  t1=$(now)
  if [ "$3" = v ]; then
    echo "default-shell: $(t show -gv default-shell)  default-command: '$(t show -gv default-command)'"
    pid=$(t list-panes -t "=$1" -F '#{pane_pid}')
    echo "right after new-session: pane_current_command=$(t list-panes -t "=$1" -F '#{pane_current_command}') ps args=$(ps -o args= -p "$pid")"
  fi
  t send-keys -t "$1:" -H $(hex "echo GATE_MAR\"\"KER_$tail"); sleep 0.3; t send-keys -t "$1:" -H 0d
  t2=$(now); seen=never
  while (( $(perl -e "print(($(now)-$t2)<60?1:0)") )); do
    if t capture-pane -p -t "$1:" -S -50 | grep -q "$want"; then seen=$(perl -e "printf '%.3f', $(now)-$t2"); break; fi
    sleep 0.025
  done
  echo "$1: new-session $(perl -e "printf '%.3f', $t1-$t0") s; marker after Enter: $seen s"
  if [ "$3" = v ]; then echo '--- pane'; t capture-pane -p -t "$1:" | sed '/^$/d' | sed "s/$(hostname -s)/HOST/g"; echo '---'; fi
  t kill-session -t "=$1"
}
tmux -V; /bin/zsh --version; uptime
# A keeper session so the server stays up between cases.
t new-session -d -s keep 'sleep 600'
echo '== 1. rc sleeps 8 s, keys typed before the first prompt'; one slow "$tmp/slow" v
echo "== 2. the user's own startup files, five times"; for i in 1 2 3 4 5; do one own$i "$tmp/own" q; done
