#!/bin/bash
# Private tmux sockets only: everything lives under one mktemp folder.
set -u
T=$(mktemp -d "${TMPDIR:-/tmp}/sp.XXXXXX"); T=${T%/}
PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [ -n "$p" ] && kill -9 "$p" 2>/dev/null; done; rm -rf "$T"; }
trap cleanup EXIT
unset TMUX
export TMUX_TMPDIR="$T/priv"; mkdir -p "$TMUX_TMPDIR"
TM=$(command -v tmux); $TM -V
state() { [ -S "$1" ] && echo socket-present || echo absent; }
new() { "$TM" "$@" -f /dev/null new-session -d -s s 'sleep 60'; }
pid() { "$TM" "$@" display-message -p '#{pid}'; }
gone() { for _ in $(seq 200); do kill -0 "$1" 2>/dev/null || return 0; sleep 0.02; done; return 1; }

echo "## 1 socket left after each exit path (-L under private TMUX_TMPDIR)"
D="$TMUX_TMPDIR/tmux-$(id -u)"
new -L a; p=$(pid -L a); "$TM" -L a kill-server; gone $p; echo "kill-server: $(state $D/a)"
new -L b; p=$(pid -L b); "$TM" -L b kill-session -t =s; gone $p; echo "last session killed: $(state $D/b)"
new -L c; p=$(pid -L c); kill -TERM $p; gone $p; echo "SIGTERM: $(state $D/c)"
new -L d; p=$(pid -L d); kill -KILL $p; gone $p; echo "SIGKILL: $(state $D/d)"

echo "## 2 client messages"
echo "stale file:"; "$TM" -L a list-sessions 2>&1 | sed "s|$T|T|g"; echo "exit ${PIPESTATUS[0]}; after probe $(state $D/a)"
echo "no file:";    "$TM" -L zz list-sessions 2>&1 | sed "s|$T|T|g"; echo "after probe $(state $D/zz)"
: > "$D/plain"; echo "regular file:"; "$TM" -L plain list-sessions 2>&1 | sed "s|$T|T|g"
new -L e; p=$(pid -L e); PIDS+=($p); kill -STOP $p
( "$TM" -L e list-sessions >/dev/null 2>&1 & c=$!; sleep 2; if kill -0 $c 2>/dev/null; then echo "stopped server: probe still waiting after 2 s"; kill -9 $c; else echo "stopped server: probe returned"; fi; wait $c 2>/dev/null )
kill -CONT $p; "$TM" -L e kill-server; gone $p

echo "## 3 -S inside a temp dir"
echo "TMPDIR bytes: ${#TMPDIR}"
S="$T/s"; new -S "$S"; p=$(pid -S "$S"); echo "path bytes ${#S}, server up $p, $(state $S)"
ls "$T"
rm -rf "$T/priv.none"; mkdir "$T/h"; H="$T/h/s"; new -S "$H"; p2=$(pid -S "$H"); PIDS+=($p2)
"$TM" -S "$H" kill-server; rm -rf "$T/h"; gone $p2 && echo "folder removed right after kill-server: server $p2 exited, folder $([ -e $T/h ] && echo present || echo absent)"
"$TM" -S "$S" kill-server; gone $p
miss=0; for i in $(seq 100); do mkdir "$T/r"; new -S "$T/r/s"; q=$(pid -S "$T/r/s"); "$TM" -S "$T/r/s" kill-server; rm -rf "$T/r" || miss=$((miss+1)); gone $q || { miss=$((miss+1)); PIDS+=($q); }; [ -e "$T/r" ] && miss=$((miss+1)); done; echo "100 runs of kill-server then rm -rf: $miss failures"

echo "## 4 length limit"
base="$T/"; for len in 103 104; do n=$((len-${#base})); name=$(printf 'x%.0s' $(seq $n)); printf '%s bytes: ' $len; out=$(new -S "$base$name" 2>&1); rc=$?; echo "rc=$rc $(echo "$out" | sed "s|$T|T|g; s/xxxx*/x.../")"; [ $rc = 0 ] && "$TM" -S "$base$name" kill-server; done

echo "## 5 -L with a slash in the name"
mkdir "$T/l"; new -L "../../l/s" 2>&1; echo "$(state $T/l/s)"; "$TM" -L "../../l/s" kill-server 2>/dev/null

echo "## 6 cost (100 servers each)"
export LC_ALL=C
for mode in kill kill+wait; do python3 -I - "$TM" "$T" "$mode" <<'PY'
import os, subprocess, sys, time
tm, t, mode = sys.argv[1:]
tot = []
for i in range(100):
    s = f"{t}/c"
    subprocess.run([tm, "-S", s, "-f", "/dev/null", "new-session", "-d", "sleep 60"], check=True)
    pid = int(subprocess.check_output([tm, "-S", s, "display-message", "-p", "#{pid}"]))
    a = time.perf_counter()
    subprocess.run([tm, "-S", s, "kill-server"], check=True)
    if mode == "kill+wait":
        while True:
            try: os.kill(pid, 0)
            except ProcessLookupError: break
            time.sleep(0.001)
    tot.append((time.perf_counter() - a) * 1000)
    while True:
        try: os.kill(pid, 0); time.sleep(0.001)
        except ProcessLookupError: break
tot.sort()
print(f"{mode}: median {tot[50]:.1f} ms, p95 {tot[95]:.1f} ms, max {tot[-1]:.1f} ms")
PY
done

echo "## 7 TMUX_TMPDIR = a tempfile-shaped folder, gate-shaped name"
G=$(mktemp -d "${TMPDIR%/}/.tmpXXXXXX")
TMUX_TMPDIR="$G" "$TM" -L switchboard-test-gate-99999-10 -f /dev/null new-session -d 'sleep 60' 2>&1 | sed "s|$G|G|g"
TMUX_TMPDIR="$G" "$TM" -L switchboard-test-gate-99999-10 kill-server 2>/dev/null
echo "-S G/s: $(new -S "$G/s" 2>&1 && echo started, ${#G}+2 bytes)"; "$TM" -S "$G/s" kill-server; rm -rf "$G"

echo "## 8 live server with a full accept queue"
new -L f; p=$(pid -L f); PIDS+=($p); kill -STOP $p
python3 -I - "$D/f" "$TM" "$T" <<'PY'
import socket, subprocess, sys
path, tm, t = sys.argv[1:]
held = []
for i in range(400):
    s = socket.socket(socket.AF_UNIX); s.setblocking(False)
    try: s.connect(path)
    except OSError as e:
        print(f"connect {i+1} failed: errno {e.errno} {e.strerror}"); s.close(); break
    held.append(s)
try:
    r = subprocess.run([tm, "-S", path, "list-sessions"], capture_output=True, text=True, timeout=2)
    print("tmux probe:", r.stderr.replace(t, "T").strip(), "exit", r.returncode)
except subprocess.TimeoutExpired:
    print("tmux probe: still waiting after 2 s")
PY
kill -CONT $p; sleep 1; echo "after CONT: $("$TM" -L f list-sessions 2>&1 | cut -c1-20)"; "$TM" -L f kill-server

echo "## 9 probe cost on 1000 stale sockets"
python3 -I - "$D" <<'PY'
import socket, sys
for i in range(1000):
    s = socket.socket(socket.AF_UNIX); s.bind(f"{sys.argv[1]}/switchboard-test-stale-{i}"); s.close()
PY
start=$(python3 -I -c 'import time;print(time.time())'); n=0
for f in "$D"/switchboard-test-stale-*; do msg=$("$TM" -S "$f" list-sessions 2>&1); case $msg in "no server running on "*) n=$((n+1));; esac; done
python3 -I -c "import time;print('%d of 1000 answered no server running, %.1f s' % ($n, time.time()-$start))"
