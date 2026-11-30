#!/bin/sh
# Spike 28: hook order when a Claude Code pane is killed and replaced, and on /clear.
# Sends no prompt, so no model call. Needs a directory Claude Code already trusts.
set -eu
SOCK=switchboard-test-spike28
CWD=$(mktemp -d "$HOME/code_repos/spike28.XXXXXX")
WORK=$(mktemp -d /tmp/spike28.XXXXXX)
LOG="$WORK/hooks.log"
CLAUDE=$(command -v claude)
t() { tmux -L "$SOCK" -f /dev/null "$@"; }
trap 't kill-server 2>/dev/null || true; rm -rf "$CWD"' EXIT

cat >"$WORK/log.py" <<'PY'
import json, sys, time
d = json.load(sys.stdin)
with open(sys.argv[1], "a") as f:
    f.write("%d %s %s session=%s reason=%s source=%s\n" % (
        time.time() * 1000, sys.argv[2], d["hook_event_name"], d["session_id"][:8],
        d.get("reason", "-"), d.get("source", "-")))
PY
hook() { printf '"%s":[{"hooks":[{"type":"command","command":"python3 -I %s/log.py %s $PANE_LABEL","timeout":5}]}]' "$1" "$WORK" "$LOG"; }
printf '{"hooks":{%s,%s,%s}}' "$(hook SessionStart)" "$(hook SessionEnd)" "$(hook UserPromptSubmit)" >"$WORK/settings.json"

start() { # name label uuid
    t new-session -d -s "$1" -c "$CWD" -x 120 -y 40 -e "PANE_LABEL=$2" \
        "$CLAUDE" --session-id "$3" --model haiku --settings "$WORK/settings.json"
}
waitfor() { # pattern
    i=0
    until grep -q "$1" "$LOG" 2>/dev/null; do
        i=$((i + 1))
        if [ "$i" -gt 150 ]; then echo "timeout waiting for $1"; t capture-pane -p -t "$2" || true; return 1; fi
        sleep 0.2
    done
}
now() { python3 -I -c 'import time; print(int(time.time()*1000))'; }

claude --version
tmux -V
t new-session -d -s hold sleep 600
for n in 1 2 3; do
    old=$(uuidgen | tr A-Z a-z); new=$(uuidgen | tr A-Z a-z)
    : >"$LOG"
    echo "== trial $n: old=$(echo "$old" | cut -c1-8) new=$(echo "$new" | cut -c1-8)"
    start p old "$old"
    waitfor 'old SessionStart' p
    sleep 4
    echo "$(now) kill-session issued"
    t kill-session -t =p
    echo "$(now) kill-session returned"
    start p new "$new"
    echo "$(now) replacement spawned"
    waitfor 'new SessionStart' p
    sleep 4
    sort -n "$LOG"
    if [ "$n" = 3 ]; then
        : >"$LOG"
        echo "== /clear in the replacement pane"
        t send-keys -t =p: -l /clear
        sleep 1
        t send-keys -t =p: Enter
        waitfor 'new SessionStart' p
        sleep 4
        cat "$LOG"
        echo "(file order above)"
    fi
    t kill-session -t =p
    sleep 3
done
