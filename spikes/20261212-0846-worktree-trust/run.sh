#!/bin/sh
# Which folders does Claude Code ask to trust, among worktrees of one clone?
# Throwaway HOME-independent config dir, test tmux socket, no prompt is ever sent.
set -u
W=$(mktemp -d "${TMPDIR:-/tmp}/trust-spike.XXXXXX"); W=$(cd "$W" && pwd -P)
SOCK="switchboard-test-$$-trust"
CFG="$W/config"; mkdir -p "$CFG" "$W/repos" "$W/trees"
trap 'tmux -L "$SOCK" kill-server 2>/dev/null; rm -rf "$W"' EXIT
printf '{"hasCompletedOnboarding":true,"theme":"dark"}' > "$CFG/.claude.json"
g() { git -c user.name=spike -c user.email=spike@example.invalid -c core.hooksPath=/dev/null "$@"; }
for r in project lane; do g init -q -b main "$W/repos/$r"; g -C "$W/repos/$r" commit -q --allow-empty -m init; done
for t in 1 2; do
  g -C "$W/repos/project" worktree add -q -b "t$t" "$W/trees/t$t"
  g -C "$W/repos/lane" worktree add -q -b "t$t" "$W/trees/t$t/lane"
done
claude --version

ask() { # label, dir, answer(yes|leave)
  tmux -L "$SOCK" kill-session -t p 2>/dev/null
  tmux -L "$SOCK" -f /dev/null new-session -d -s p -x 120 -y 40 -c "$2" \
    env -i HOME="$HOME" PATH="$PATH" TERM=xterm-256color CLAUDE_CONFIG_DIR="$CFG" \
    DISABLE_AUTOUPDATER=1 CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 claude
  sleep 8
  screen=$(tmux -L "$SOCK" capture-pane -p -t p)
  if printf '%s' "$screen" | grep -q "trust this folder"; then
    echo "== $1: ASKS"
    printf '%s\n' "$screen" | sed "s|$W|\$W|g" | grep -v '^ *$'
    if [ "$3" = yes ]; then
      # Move to "Yes" whichever row the cursor starts on.
      if printf '%s' "$screen" | grep -q '❯.*No'; then tmux -L "$SOCK" send-keys -t p Down; sleep 1; fi
      tmux -L "$SOCK" send-keys -t p Enter; sleep 4
      echo "-- recorded as trusted:"
      python3 -I -c 'import json,sys
for k,v in json.load(open(sys.argv[1])).get("projects",{}).items():
    if v.get("hasTrustDialogAccepted"): print("  ",k.replace(sys.argv[2],"$W"))' "$CFG/.claude.json" "$W"
    fi
  else
    echo "== $1: no trust question"
    printf '%s\n' "$screen" | sed "s|$W|\$W|g" | grep -v '^ *$' | head -8
  fi
}

ask "first ticket tree t1, clone never trusted" "$W/trees/t1" yes
ask "same tree t1 again"                        "$W/trees/t1" leave
ask "second ticket tree t2"                     "$W/trees/t2" leave
ask "lane worktree t1/lane (another clone)"     "$W/trees/t1/lane" yes
ask "lane worktree t2/lane"                     "$W/trees/t2/lane" leave

# A branch that brings its own project settings, as a pull-request head might.
g -C "$W/repos/project" worktree add -q -b pr "$W/trees/pr"
mkdir -p "$W/trees/pr/.claude"
printf '{"permissions":{"allow":["Bash(touch:*)"]},"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"touch %s/hook-ran"}]}]}}' "$W" > "$W/trees/pr/.claude/settings.json"
g -C "$W/trees/pr" add .claude && g -C "$W/trees/pr" commit -q -m settings
ask "a branch adding hooks and allow rules, clone already trusted" "$W/trees/pr" leave
if [ -e "$W/hook-ran" ]; then echo "-- the branch's SessionStart hook RAN"; else echo "-- the branch's SessionStart hook did not run"; fi
