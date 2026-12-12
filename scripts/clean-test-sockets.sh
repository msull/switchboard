#!/bin/sh
# Removes stale tmux socket files from tmux's default directory,
# `${TMUX_TMPDIR:-/tmp}/tmux-<uid>`. tmux never unlinks its socket when a
# server exits, so a test server started by name (a spike, a throwaway
# instance, an older checkout) leaves a `switchboard-test*` file here.
# Manual only: nothing runs it at test start.
#
# A file is removed only when it is a socket named `switchboard-test*`
# and `tmux list-sessions` on it answers `no server running on`, the one
# message that proves the connect was refused. Any other answer keeps
# the file: a live server, `error connecting` (permissions, not a
# socket), a timeout, anything unknown. The probe starts no server and
# kills none. The glob cannot match `switchboard`, the app's socket.
#
# Known gap: a live server whose accept queue (128) is full also answers
# `no server running`, so its file would go; an idle test server has no
# such queue.
set -u

dir=${TMUX_TMPDIR:-/tmp}/tmux-$(id -u)
if [ ! -d "$dir" ]; then
    echo "no $dir: nothing to clean"
    exit 0
fi

# A stopped or wedged server makes the probe wait without end. `timeout`
# ends only the probe client this script started.
if command -v timeout >/dev/null 2>&1; then
    probe() { timeout 5 tmux -S "$1" list-sessions 2>&1; }
else
    probe() { tmux -S "$1" list-sessions 2>&1; }
fi

removed=0
kept=0
for path in "$dir"/switchboard-test*; do
    [ -S "$path" ] || continue
    answer=$(probe "$path" </dev/null)
    case $answer in
        "no server running on "*)
            if rm -f "$path"; then
                removed=$((removed + 1))
            else
                kept=$((kept + 1))
            fi
            ;;
        *)
            kept=$((kept + 1))
            ;;
    esac
done

echo "removed $removed stale socket(s), kept $kept, in $dir"
