#!/bin/sh
# Make `tmux source-file -` fail in several ways while the line holds a
# sentinel value, and record whether stderr repeats it.
W=$(mktemp -d)
T="tmux -S $W/switchboard-test-s -f /dev/null"
V=SENTINEL-VALUE
try() {
  name=$1; line=$2
  printf '%s\n' "$line" | $T start-server \; source-file - >"$W/out" 2>"$W/err"
  rc=$?
  for f in err out; do
    case $(cat "$W/$f") in *$V*) leak=yes ;; *) leak=no ;; esac
    printf '%s: exit %s, std%s has the value: %s | %.200s\n' "$name" "$rc" "$f" "$leak" "$(cat "$W/$f")"
  done
}
$T new-session -d -s keep
try "duplicate session" "new-session -d -s keep -e \"K=$V\""
try "unknown flag"      "new-session -Z -e \"K=$V\""
try "missing cwd"       "new-session -d -s a -c /nonexistent -e \"K=$V\""
try "unclosed quote"    "new-session -d -s b -e \"K=$V"
try "stray brace"       "new-session -d -s c -e \"K=$V\" }"
try "bad -x"            "new-session -d -s d -x zero -e \"K=$V\""
try "value as command"  "$V"
try "too long"          "new-session -d -s e -e \"K=$V\" \"$(head -c 40000 /dev/zero | tr '\0' a)\""
$T kill-server
rm -rf "$W"
