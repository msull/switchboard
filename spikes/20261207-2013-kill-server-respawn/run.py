#!/usr/bin/env python3
"""kill-server followed at once by the app's spawn argv, on a private socket."""

import os
import pty
import signal
import subprocess
import tempfile
import threading
import time

SOCK = f"switchboard-test-spike463-{os.getpid()}"
TMP = tempfile.mkdtemp(prefix="sb463-")
ENV = {
    "HOME": os.environ["HOME"],
    "PATH": os.environ["PATH"],
    "TERM": "xterm-256color",
    "LANG": "en_US.UTF-8",
}
CONF = os.path.join(TMP, "tmux.conf")
with open(CONF, "w") as f:
    f.write("set -g remain-on-exit on\nset -g window-size latest\n")
BASE = ["tmux", "-L", SOCK, "-f", CONF]


def tmux(*args, stdin=None):
    return subprocess.run(
        BASE + list(args), input=stdin, capture_output=True, text=True, env=ENV, timeout=30
    )


def spawn(name, command="sleep 300"):
    line = f"new-session -d -s {name} -x 200 -y 50 '{command}'\n"
    return tmux("start-server", ";", "source-file", "-", stdin=line)


def server_pid():
    return tmux("display-message", "-p", "#{pid}").stdout.strip()


def sessions():
    return tmux("list-sessions", "-F", "#{session_name}").stdout.split()


def pane_pids():
    return [int(p) for p in tmux("list-panes", "-a", "-F", "#{pane_pid}").stdout.split()]


def alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False


def attach(name):
    """A real attached client on a pty, drained by a thread."""
    pid, fd = pty.fork()
    if pid == 0:
        os.execvpe("tmux", BASE + ["attach-session", "-t", name], ENV)

    def drain():
        try:
            while os.read(fd, 65536):
                pass
        except OSError:
            pass

    threading.Thread(target=drain, daemon=True).start()
    for _ in range(100):
        if tmux("list-clients").stdout.strip():
            return pid
        time.sleep(0.02)
    raise RuntimeError("client did not attach")


def reap(pid):
    for sig in (signal.SIGCONT, signal.SIGKILL):
        try:
            os.kill(pid, sig)
        except ProcessLookupError:
            pass
    try:
        os.waitpid(pid, 0)
    except ChildProcessError:
        pass


def trials(label, n, panes, client):
    ok, failed, errors, changed, lingering, kill_ms = 0, 0, {}, 0, 0, []
    for _ in range(n):
        tmux("kill-server")
        time.sleep(0.3)
        for i in range(panes):
            r = spawn(f"old{i}")
            assert r.returncode == 0, r.stderr
        before, old_panes = server_pid(), pane_pids()
        c = attach("old0") if client else None
        if client == "stopped":
            os.kill(c, signal.SIGSTOP)
        t = time.monotonic()
        k = tmux("kill-server")
        kill_ms.append((time.monotonic() - t) * 1000)
        assert k.returncode == 0, k.stderr
        r = spawn("new")
        lingering += any(alive(p) for p in old_panes)
        if r.returncode == 0 and sessions() == ["new"]:
            ok += 1
            changed += server_pid() != before
        else:
            failed += 1
            key = f"rc={r.returncode} stderr={r.stderr.strip()!r} sessions={sessions()}"
            errors[key] = errors.get(key, 0) + 1
        if c:
            reap(c)
    print(
        f"{label}: ok={ok}/{n} new_pid={changed}/{ok} failed={failed} "
        f"old_pane_alive_after_respawn={lingering}/{n} kill_ms_max={max(kill_ms):.0f}"
    )
    for key, count in errors.items():
        print(f"  {count}x {key}")


def signals():
    tmux("kill-server")
    time.sleep(0.3)
    got = os.path.join(TMP, "got")
    ready = os.path.join(TMP, "ready")
    script = os.path.join(TMP, "slow.py")
    with open(script, "w") as f:
        f.write(
            "import os, signal, sys, time\n"
            "def h(n, _):\n"
            f"    open({got!r}, 'a').write(signal.Signals(n).name + '\\n')\n"
            "    time.sleep(1.5)\n"
            "    sys.exit(0)\n"
            "signal.signal(signal.SIGHUP, h)\n"
            "signal.signal(signal.SIGTERM, h)\n"
            f"open({ready!r}, 'w').close()\n"
            "time.sleep(60)\n"
        )
    spawn("slow", f"exec python3 -I {script}")
    spawn("deaf", 'trap "" HUP; exec sleep 20')
    for _ in range(200):
        if os.path.exists(ready):
            break
        time.sleep(0.02)
    time.sleep(0.3)
    pids = dict(
        line.split()
        for line in tmux(
            "list-panes", "-a", "-F", "#{session_name} #{pane_pid}"
        ).stdout.splitlines()
    )
    slow, deaf = int(pids["slow"]), int(pids["deaf"])
    t = time.monotonic()
    tmux("kill-server")
    r = spawn("new")
    print(f"respawn rc={r.returncode} after {(time.monotonic() - t) * 1000:.0f} ms")
    print(f"  at respawn: slow-exit pane alive={alive(slow)} HUP-ignoring pane alive={alive(deaf)}")
    while alive(slow) and time.monotonic() - t < 10:
        time.sleep(0.05)
    print(f"  slow-exit pane gone after {(time.monotonic() - t) * 1000:.0f} ms")
    with open(got) as f:
        print(f"  signals it received: {f.read().split()}")
    print(f"  HUP-ignoring pane alive={alive(deaf)}")
    if alive(deaf):
        os.kill(deaf, signal.SIGKILL)


def main():
    print(subprocess.run(["tmux", "-V"], capture_output=True, text=True).stdout.strip())
    try:
        trials("no client, 1 pane", 100, 1, None)
        trials("no client, 30 panes", 20, 30, None)
        trials("attached client, 30 panes", 20, 30, "live")
        trials("stopped client, 3 panes", 5, 3, "stopped")
        signals()
    finally:
        tmux("kill-server")


if __name__ == "__main__":
    main()
