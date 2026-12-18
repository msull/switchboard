#!/bin/sh
# The pane command line as `shell_quote` (src/adapters/tmux.rs) builds it,
# run by tmux's default-shell. Private test socket, killed on exit.
S=switchboard-test-pane-shell
T=$(mktemp -d)
trap 'tmux -L $S kill-server 2>/dev/null; rm -rf "$T"' EXIT
cat > "$T/argv" <<'P'
#!/bin/sh
{ for a in "$@"; do printf '<%s>' "$a"; done; echo; } > "$(dirname "$0")/out"
P
chmod +x "$T/argv"
for sh in /bin/sh /bin/bash /bin/zsh; do
  for word in '=ls' '=nosuchthing' "'=ls'" "'a b \$HOME ; \`id\` it'\\''s'"; do
    tmux -L $S kill-server 2>/dev/null; sleep 0.3
    printf 'set -g default-shell %s\nset -g remain-on-exit on\n' "$sh" > "$T/conf"
    printf 'new-session -d -s s -x 200 -y 20 "%s"\n' "$(printf '%s %s' "$T/argv" "$word" | sed 's/[\\"$~]/\\&/g')" |
      tmux -L $S -f "$T/conf" start-server \; source-file -
    sleep 1
    status=$(tmux -L $S display-message -p -t s '#{pane_dead_status}')
    text=$(tmux -L $S capture-pane -p -J -t s | grep -E 'not found|error' | sed "s#$T#\$TMP#g; s#$HOME#\$HOME#g")
    got=$(cat "$T/out" 2>/dev/null); rm -f "$T/out"
    printf '%s | word %s | status %s | argv %s %s\n' "$sh" "$word" "$status" "${got:-(not run)}" "$text"
  done
done
